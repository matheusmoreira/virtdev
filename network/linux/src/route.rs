//! Bounded read-only kernel route lookup. No inferred host classification.
use crate::io::{Errno, Event, Poller, monotonic_now};
use core::ptr;
use linux::{definitions::*, system_calls as sys};
use smoltcp::wire::IpAddress;

pub struct RouteLookup {
    fd: i32,
    monitor: i32,
    poller: Poller,
    sequence: u32,
}
impl Drop for RouteLookup {
    fn drop(&mut self) {
        // SAFETY: exclusively owned, no close retry.
        let _ = unsafe { sys::close(self.fd) };
        let _ = unsafe { sys::close(self.monitor) };
    }
}
impl RouteLookup {
    pub fn new() -> Result<Self, Errno> {
        let poller = Poller::new()?;
        let fd = sys::socket(AF_NETLINK, SOCK_RAW | SOCK_NONBLOCK | SOCK_CLOEXEC, 0)?;
        let monitor = match sys::socket(AF_NETLINK, SOCK_RAW | SOCK_NONBLOCK | SOCK_CLOEXEC, 0) {
            Ok(fd) => fd,
            Err(error) => {
                let _ = unsafe { sys::close(fd) };
                return Err(error);
            }
        };
        let result = Self {
            fd,
            monitor,
            poller,
            sequence: 0,
        };
        let mut addr = [0u8; 12];
        addr[..2].copy_from_slice(&(AF_NETLINK as u16).to_ne_bytes());
        // SAFETY: initialized sockaddr_nl, auto-assigned port ID, no multicast groups.
        unsafe {
            sys::bind(fd, addr.as_ptr(), 12)?;
            sys::connect(fd, addr.as_ptr(), 12)?;
        }
        // Subscribe before admission. Any address/link/route change makes this
        // session offline, so cached flows cannot inherit changed zone authority.
        addr[8..12].copy_from_slice(&0x551u32.to_ne_bytes());
        unsafe {
            sys::bind(monitor, addr.as_ptr(), 12)?;
        }
        result.poller.add(fd, 0, EPOLLIN)?;
        Ok(result)
    }
    pub fn descriptor(&self) -> i32 {
        self.monitor
    }
    pub fn changed(&self) -> bool {
        let mut byte = 0u8;
        // SAFETY: one writable byte; peek preserves the indication permanently.
        !matches!(
            unsafe {
                sys::recvfrom(
                    self.monitor,
                    &mut byte,
                    1,
                    MSG_DONTWAIT | MSG_PEEK,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            },
            Err(Errno::EAGAIN | Errno::EINTR)
        )
    }
    /// Actual RTN_LOCAL from the route selected by Linux. A lookup or parsing
    /// failure denies admission; it never substitutes a WAN classification.
    pub fn is_host(&mut self, destination: IpAddress) -> Result<bool, Errno> {
        if self.changed() {
            return Err(Errno::ENETDOWN);
        }
        self.sequence = self.sequence.checked_add(1).ok_or(Errno::EOVERFLOW)?;
        let mut request = [0u8; 48];
        let mut address = [0u8; 16];
        let (family, count) = match destination {
            IpAddress::Ipv4(ip) => {
                address[..4].copy_from_slice(&ip.octets());
                (AF_INET as u8, 4)
            }
            IpAddress::Ipv6(ip) => {
                address.copy_from_slice(&ip.octets());
                (AF_INET6 as u8, 16)
            }
        };
        let bytes = &address[..count];
        let length = 32 + bytes.len();
        request[..4].copy_from_slice(&(length as u32).to_ne_bytes());
        request[4..6].copy_from_slice(&26u16.to_ne_bytes()); // RTM_GETROUTE
        request[6..8].copy_from_slice(&1u16.to_ne_bytes()); // NLM_F_REQUEST
        request[8..12].copy_from_slice(&self.sequence.to_ne_bytes());
        request[16] = family;
        request[17] = (bytes.len() * 8) as u8;
        request[28..30].copy_from_slice(&((4 + bytes.len()) as u16).to_ne_bytes());
        request[30..32].copy_from_slice(&1u16.to_ne_bytes()); // RTA_DST
        request[32..length].copy_from_slice(bytes);
        // SAFETY: request contains one complete initialized netlink message.
        let n = unsafe {
            sys::sendto(
                self.fd,
                request.as_ptr(),
                length,
                MSG_DONTWAIT,
                ptr::null(),
                0,
            )?
        };
        if n != length {
            return Err(Errno::EIO);
        }
        let end = monotonic_now()? + smoltcp::time::Duration::from_millis(100);
        let mut reply = [0u8; 8192];
        for _ in 0..32 {
            let mut sender = [0u8; 12];
            let mut sender_len = 12;
            // SAFETY: bounded initialized payload and sockaddr outputs.
            let n = match unsafe {
                sys::recvfrom(
                    self.fd,
                    reply.as_mut_ptr(),
                    reply.len(),
                    MSG_DONTWAIT | MSG_TRUNC,
                    sender.as_mut_ptr(),
                    &mut sender_len,
                )
            } {
                Ok(n) => n,
                Err(Errno::EAGAIN | Errno::EINTR) => {
                    if monotonic_now()? >= end {
                        return Err(Errno::ETIMEDOUT);
                    }
                    let mut event = [Event { events: 0, data: 0 }];
                    match self.poller.wait(&mut event, 10) {
                        Ok(_) | Err(Errno::EINTR) => {}
                        Err(e) => return Err(e),
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            if n > reply.len() || n < 16 || sender_len != 12 || sender[4..8] != [0; 4] {
                return Err(Errno::EIO);
            }
            let size = u32::from_ne_bytes(reply[..4].try_into().unwrap()) as usize;
            let sequence = u32::from_ne_bytes(reply[8..12].try_into().unwrap());
            if sequence != self.sequence {
                continue;
            }
            if size > n || size < 28 {
                return Err(Errno::EIO);
            }
            if u16::from_ne_bytes(reply[4..6].try_into().unwrap()) != 24 || reply[16] != family {
                return Err(Errno::ENETUNREACH);
            }
            return match reply[23] {
                2 => Ok(true),
                1 => Ok(false),
                _ => Err(Errno::ENETUNREACH),
            };
        }
        Err(Errno::ETIMEDOUT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn kernel_route_lookup_recognizes_both_loopback_families() {
        let mut routes = RouteLookup::new().unwrap();
        assert_eq!(routes.is_host("127.0.0.1".parse().unwrap()), Ok(true));
        assert_eq!(routes.is_host("::1".parse().unwrap()), Ok(true));
    }
}
