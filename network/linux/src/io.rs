//! Owned nonblocking sockets and epoll, without libc or an allocator.

use core::{mem::size_of, ptr};
use linux::definitions::*;
use linux::system_calls as sys;
pub use linux::{Errno, FileDescriptor};

/// Architecture-correct epoll event layout supplied by liblinux.
pub use linux::definitions::epoll_event as Event;

struct Descriptor(FileDescriptor);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: this descriptor is exclusively owned, never duplicated or
        // transferred. Linux releases it even if close reports EINTR; do not retry.
        let _ = unsafe { sys::close(self.0) };
    }
}

/// An owned, nonblocking IPv4/IPv6 TCP socket. Dropping it closes the descriptor.
pub struct TcpSocket {
    fd: Descriptor,
    connected: bool,
}

/// Host SSH ingress is always bound to IPv4 loopback. Binding port zero lets
/// the kernel reserve a free port without a check-then-bind race.
pub struct TcpListener(Descriptor);

impl TcpListener {
    pub fn bind_loopback(port: u16) -> Result<Self, Errno> {
        let fd = Descriptor(sys::socket(
            AF_INET,
            SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC,
            0,
        )?);
        let mut address = [0u8; 16];
        address[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
        address[2..4].copy_from_slice(&port.to_be_bytes());
        address[4..8].copy_from_slice(&[127, 0, 0, 1]);
        // SAFETY: initialized sockaddr_in bytes remain readable for the call.
        unsafe {
            sys::bind(fd.0, address.as_ptr(), address.len() as i32)?;
        }
        sys::listen(fd.0, 16)?;
        Ok(Self(fd))
    }

    pub fn port(&self) -> Result<u16, Errno> {
        let mut address = [0u8; 16];
        let mut len = address.len() as i32;
        // SAFETY: both outputs have writable initialized storage of their stated sizes.
        unsafe {
            // Linux UAPI syscall numbers; liblinux does not yet wrap getsockname.
            #[cfg(target_arch = "x86_64")]
            const GETSOCKNAME: usize = 51;
            #[cfg(target_arch = "aarch64")]
            const GETSOCKNAME: usize = 204;
            Errno::from_system_call(linux::system_call!(
                GETSOCKNAME,
                self.0.0 as usize,
                address.as_mut_ptr() as usize,
                ptr::from_mut(&mut len) as usize
            ))?;
        }
        if len != 16
            || address[..2] != (AF_INET as u16).to_ne_bytes()
            || address[4..8] != [127, 0, 0, 1]
        {
            return Err(Errno::EIO);
        }
        Ok(u16::from_be_bytes([address[2], address[3]]))
    }

    pub fn descriptor(&self) -> FileDescriptor {
        self.0.0
    }

    pub fn accept(&self) -> Result<TcpSocket, Errno> {
        // SAFETY: null address pointers discard metadata. The fresh descriptor
        // becomes exclusively owned by the returned socket.
        let fd = unsafe {
            sys::accept4(
                self.0.0,
                ptr::null_mut(),
                ptr::null_mut(),
                SOCK_NONBLOCK | SOCK_CLOEXEC,
            )?
        };
        Ok(TcpSocket {
            fd: Descriptor(fd),
            connected: true,
        })
    }
}

impl TcpSocket {
    /// Start a connection. Pending connections need an epoll readiness event
    /// followed by `finish_connect` before data can be forwarded.
    pub fn connect(address: [u8; 4], port: u16) -> Result<Self, Errno> {
        Self::connect_ip(smoltcp::wire::Ipv4Address::from(address).into(), port)
    }

    pub fn connect_ip(address: smoltcp::wire::IpAddress, port: u16) -> Result<Self, Errno> {
        let (addr, len, family) = inet_address(address, port);
        let fd = Descriptor(sys::socket(
            family,
            SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC,
            0,
        )?);

        // SAFETY: addr contains a fully initialized Linux address for its family
        // and remains readable for the call. fd is open and owned here.
        let connected = match unsafe { sys::connect(fd.0, addr.as_ptr(), len) } {
            Ok(()) => true,
            Err(Errno::EINPROGRESS | Errno::EINTR) => false,
            Err(error) => return Err(error),
        };
        Ok(Self { fd, connected })
    }

    /// Borrow the descriptor for readiness registration; ownership stays here.
    pub fn descriptor(&self) -> FileDescriptor {
        self.fd.0
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// Complete a pending connect after epoll reports OUT, ERR, or HUP.
    /// SO_ERROR == 0 alone, before readiness, does not prove connection success.
    pub fn finish_connect(&mut self) -> Result<(), Errno> {
        if self.connected {
            return Ok(());
        }
        let mut error = 0i32;
        let mut len = size_of::<i32>() as i32;
        // SAFETY: both output pointers refer to initialized, writable values
        // whose sizes and lifetimes cover the complete synchronous system call.
        unsafe {
            sys::getsockopt(
                self.fd.0,
                SOL_SOCKET,
                SO_ERROR,
                ptr::from_mut(&mut error).cast(),
                &mut len,
            )?;
        }
        if len != size_of::<i32>() as i32 || !(0..=4095).contains(&error) {
            return Err(Errno::EIO);
        }
        if error != 0 {
            return Err(Errno::from_number(error as u16));
        }
        self.connected = true;
        Ok(())
    }

    /// Send once. Short sends, EAGAIN and EINTR leave the unsent bytes with the
    /// caller. MSG_NOSIGNAL prevents a closed peer from terminating the backend.
    pub fn send(&mut self, bytes: &[u8]) -> Result<usize, Errno> {
        // SAFETY: bytes remains readable for its length; the connected socket
        // needs no destination address. The descriptor stays owned by self.
        unsafe {
            sys::sendto(
                self.fd.0,
                bytes.as_ptr(),
                bytes.len(),
                MSG_NOSIGNAL | MSG_DONTWAIT,
                ptr::null(),
                0,
            )
        }
    }

    /// Receive once. Zero means EOF; an empty destination is rejected so it
    /// cannot be confused with EOF. EAGAIN and EINTR consume no bytes.
    pub fn receive(&mut self, bytes: &mut [u8]) -> Result<usize, Errno> {
        if bytes.is_empty() {
            return Err(Errno::EINVAL);
        }
        // SAFETY: bytes is writable for the advertised length. Null address
        // pointers discard peer metadata, with no additional writable storage.
        unsafe {
            sys::recvfrom(
                self.fd.0,
                bytes.as_mut_ptr(),
                bytes.len(),
                MSG_DONTWAIT,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        }
    }

    /// Send FIN after all guest bytes have been accepted, retaining reception.
    pub fn shutdown_write(&mut self) -> Result<(), Errno> {
        sys::shutdown(self.fd.0, SHUT_WR)
    }
}

// Linux UAPI sockaddr_in / sockaddr_in6, with native family/scope and network
// port/address. These layouts are identical on the supported architectures.
fn inet_address(address: smoltcp::wire::IpAddress, port: u16) -> ([u8; 28], i32, i32) {
    use smoltcp::wire::IpAddress;
    let mut bytes = [0u8; 28];
    let (family, len) = match address {
        IpAddress::Ipv4(ip) => {
            bytes[4..8].copy_from_slice(&ip.octets());
            (AF_INET, 16)
        }
        IpAddress::Ipv6(ip) => {
            bytes[8..24].copy_from_slice(&ip.octets());
            (AF_INET6, 28)
        }
    };
    bytes[..2].copy_from_slice(&(family as u16).to_ne_bytes());
    bytes[2..4].copy_from_slice(&port.to_be_bytes());
    (bytes, len, family)
}

/// One connected UDP peer. Linux filters incoming datagrams by both source
/// address and port. MSG_TRUNC reports oversize explicitly, never as valid data.
pub struct UdpSocket(Descriptor);

impl UdpSocket {
    pub fn connect(address: smoltcp::wire::IpAddress, port: u16) -> Result<Self, Errno> {
        Self::connect_protocol(address, port, 0)
    }

    /// Linux datagram ping sockets require no raw-socket capability. The host's
    /// ping_group_range still governs availability; failure remains closed.
    pub fn ping(address: smoltcp::wire::IpAddress) -> Result<Self, Errno> {
        let protocol = match address {
            smoltcp::wire::IpAddress::Ipv4(_) => 1,
            smoltcp::wire::IpAddress::Ipv6(_) => 58,
        };
        Self::connect_protocol(address, 0, protocol)
    }

    fn connect_protocol(
        address: smoltcp::wire::IpAddress,
        port: u16,
        protocol: i32,
    ) -> Result<Self, Errno> {
        let (addr, len, family) = inet_address(address, port);
        let fd = Descriptor(sys::socket(
            family,
            SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC,
            protocol,
        )?);
        // SAFETY: initialized address of the correct family and length.
        unsafe {
            sys::connect(fd.0, addr.as_ptr(), len)?;
        }
        Ok(Self(fd))
    }

    pub fn descriptor(&self) -> FileDescriptor {
        self.0.0
    }

    /// Honor the guest's fragmentation decision at the host transport boundary.
    /// A reassembled datagram may be fragmented again on a smaller host path;
    /// an unfragmentable one must instead deliver the path-MTU error to the guest.
    pub fn dont_fragment(
        &self,
        address: smoltcp::wire::IpAddress,
        enabled: bool,
    ) -> Result<(), Errno> {
        let (level, option) = match address {
            smoltcp::wire::IpAddress::Ipv4(_) => (0, 10), // IP_MTU_DISCOVER
            smoltcp::wire::IpAddress::Ipv6(_) => (41, 23), // IPV6_MTU_DISCOVER
        };
        let mode: i32 = if enabled { 2 } else { 0 }; // PMTUDISC_DO / DONT
        // SAFETY: initialized readable i32 for the family-specific UAPI option.
        unsafe { sys::setsockopt(self.0.0, level, option, ptr::from_ref(&mode).cast(), 4) }
    }

    pub fn mtu(&self, address: smoltcp::wire::IpAddress) -> Result<u32, Errno> {
        let (level, option) = match address {
            smoltcp::wire::IpAddress::Ipv4(_) => (0, 14), // IPPROTO_IP, IP_MTU
            smoltcp::wire::IpAddress::Ipv6(_) => (41, 24), // IPPROTO_IPV6, IPV6_MTU
        };
        let mut mtu = 0u32;
        let mut length = 4;
        // SAFETY: initialized writable u32 and socklen storage, correct UAPI options.
        unsafe {
            sys::getsockopt(
                self.0.0,
                level,
                option,
                ptr::from_mut(&mut mtu).cast(),
                &mut length,
            )?;
        }
        if length != 4 || mtu == 0 {
            return Err(Errno::EIO);
        }
        Ok(mtu)
    }

    pub fn send(&mut self, bytes: &[u8]) -> Result<(), Errno> {
        // SAFETY: complete readable payload; connected peer supplies destination.
        let n = unsafe {
            sys::sendto(
                self.0.0,
                bytes.as_ptr(),
                bytes.len(),
                MSG_DONTWAIT | MSG_NOSIGNAL,
                ptr::null(),
                0,
            )?
        };
        if n == bytes.len() {
            Ok(())
        } else {
            Err(Errno::EIO)
        }
    }

    /// Zero is a valid empty datagram. An oversized datagram is consumed and
    /// rejected; callers must never emit its truncated prefix.
    pub fn receive(&mut self, bytes: &mut [u8]) -> Result<usize, Errno> {
        // SAFETY: writable payload buffer; null pointers discard peer metadata.
        let n = unsafe {
            sys::recvfrom(
                self.0.0,
                bytes.as_mut_ptr(),
                bytes.len(),
                MSG_DONTWAIT | MSG_TRUNC,
                ptr::null_mut(),
                ptr::null_mut(),
            )?
        };
        if n <= bytes.len() {
            Ok(n)
        } else {
            Err(Errno::EMSGSIZE)
        }
    }
}

/// Owned Unix stream listener for one QEMU link. The caller must put pathname
/// sockets in a private directory. Binding never unlinks an existing entry;
/// pathname cleanup belongs to the owner of that directory after process exit.
pub struct UnixListener(Descriptor);

fn unix_address(path: &[u8]) -> Result<(sockaddr_un, i32), Errno> {
    if path.first() != Some(&b'/') || path.len() >= UNIX_PATH_MAX || path.contains(&0) {
        return Err(Errno::EINVAL);
    }
    let mut address = sockaddr_un {
        sun_family: AF_UNIX as u16,
        sun_path: [0; UNIX_PATH_MAX],
    };
    address.sun_path[..path.len()].copy_from_slice(path);
    let length = core::mem::offset_of!(sockaddr_un, sun_path) + path.len() + 1;
    Ok((address, length as i32))
}

impl UnixListener {
    pub fn bind(path: &[u8]) -> Result<Self, Errno> {
        let (address, length) = unix_address(path)?;
        let fd = Descriptor(sys::socket(
            AF_UNIX,
            SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC,
            0,
        )?);
        // SAFETY: address is initialized, including the terminating NUL, and
        // remains readable for length bytes for the complete call.
        unsafe { sys::bind(fd.0, ptr::from_ref(&address).cast(), length)? };
        sys::listen(fd.0, 1)?;
        Ok(Self(fd))
    }

    pub fn descriptor(&self) -> FileDescriptor {
        self.0.0
    }

    pub fn accept(&self) -> Result<UnixStream, Errno> {
        // SAFETY: null address pointers discard peer metadata. The returned
        // descriptor is fresh and becomes exclusively owned by UnixStream.
        let fd = unsafe {
            sys::accept4(
                self.0.0,
                ptr::null_mut(),
                ptr::null_mut(),
                SOCK_NONBLOCK | SOCK_CLOEXEC,
            )?
        };
        Ok(UnixStream(TcpSocket {
            fd: Descriptor(fd),
            connected: true,
        }))
    }
}

/// Owned nonblocking Unix stream. The stream I/O and half-close operations
/// have the same semantics as TCP; it never attempts a network connection.
pub struct UnixStream(TcpSocket);

impl UnixStream {
    pub fn descriptor(&self) -> FileDescriptor {
        self.0.descriptor()
    }

    pub fn send(&mut self, bytes: &[u8]) -> Result<usize, Errno> {
        self.0.send(bytes)
    }

    /// Send the remaining frame prefix and payload in one nonblocking call.
    /// The result counts bytes across both slices; errors consume neither.
    pub fn send_parts(&mut self, prefix: &[u8], payload: &[u8]) -> Result<usize, Errno> {
        // Linux 64-bit UAPI iovec and user_msghdr, shared by x86_64/aarch64.
        // liblinux has no sendmsg wrapper. Explicit padding keeps every byte
        // initialized, including padding copied by the kernel.
        #[repr(C)]
        struct IoVector {
            base: *const u8,
            len: usize,
        }
        #[repr(C)]
        struct Message {
            name: *const u8,
            name_len: u32,
            name_padding: u32,
            vectors: *const IoVector,
            vectors_len: usize,
            control: *const u8,
            control_len: usize,
            flags: i32,
            flags_padding: u32,
        }
        const {
            assert!(size_of::<IoVector>() == 16);
            assert!(size_of::<Message>() == 56);
            assert!(core::mem::offset_of!(Message, vectors) == 16);
            assert!(core::mem::offset_of!(Message, flags) == 48);
        }
        let vectors = [
            IoVector {
                base: prefix.as_ptr(),
                len: prefix.len(),
            },
            IoVector {
                base: payload.as_ptr(),
                len: payload.len(),
            },
        ];
        let message = Message {
            name: ptr::null(),
            name_len: 0,
            name_padding: 0,
            vectors: vectors.as_ptr(),
            vectors_len: vectors.len(),
            control: ptr::null(),
            control_len: 0,
            flags: 0,
            flags_padding: 0,
        };
        #[cfg(target_arch = "x86_64")]
        const SENDMSG: usize = 46;
        #[cfg(target_arch = "aarch64")]
        const SENDMSG: usize = 211;
        // SAFETY: message and vectors match the Linux UAPI above, with no
        // destination or ancillary data. Both borrowed slices remain readable
        // for their lengths throughout this synchronous call. The fd is owned.
        unsafe {
            Errno::from_system_call(linux::system_call!(
                SENDMSG,
                self.descriptor() as usize,
                ptr::from_ref(&message) as usize,
                (MSG_DONTWAIT | MSG_NOSIGNAL) as usize
            ))
        }
    }

    pub fn receive(&mut self, bytes: &mut [u8]) -> Result<usize, Errno> {
        self.0.receive(bytes)
    }
}

/// Connected, nonblocking Unix datagram output. A datagram is sent whole or
/// fails without a partial record. Used for optional per-VM packet observation.
pub struct UnixDatagram(Descriptor);

impl UnixDatagram {
    pub fn connect(path: &[u8]) -> Result<Self, Errno> {
        let (address, length) = unix_address(path)?;
        let fd = Descriptor(sys::socket(
            AF_UNIX,
            SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC,
            0,
        )?);
        // SAFETY: address is initialized and readable for length bytes.
        unsafe { sys::connect(fd.0, ptr::from_ref(&address).cast(), length)? };
        Ok(Self(fd))
    }

    /// One attempt; EAGAIN/EINTR and other errors leave retry/drop policy with
    /// the caller. No peer is read and no inbound control channel is exposed.
    pub fn send(&mut self, bytes: &[u8]) -> Result<(), Errno> {
        // SAFETY: bytes is readable for its complete length; this connected
        // datagram socket needs no destination pointer. Descriptor stays owned.
        let n = unsafe {
            sys::sendto(
                self.0.0,
                bytes.as_ptr(),
                bytes.len(),
                MSG_DONTWAIT | MSG_NOSIGNAL,
                ptr::null(),
                0,
            )?
        };
        if n == bytes.len() {
            Ok(())
        } else {
            Err(Errno::EIO)
        }
    }
}

/// Read monotonic time without libc. Reject an invalid/overflowing kernel
/// result instead of turning it into an unbounded wait or reversed deadline.
pub fn monotonic_now() -> Result<smoltcp::time::Instant, Errno> {
    let mut time = __kernel_timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: time is aligned, initialized writable storage for the full result.
    unsafe { sys::clock_gettime(CLOCK_MONOTONIC, &mut time)? };
    if time.tv_sec < 0 || !(0..1_000_000_000).contains(&time.tv_nsec) {
        return Err(Errno::EIO);
    }
    let micros = time
        .tv_sec
        .checked_mul(1_000_000)
        .and_then(|n| n.checked_add(time.tv_nsec / 1000))
        .ok_or(Errno::EOVERFLOW)?;
    Ok(smoltcp::time::Instant::from_micros(micros))
}

/// Level-triggered epoll interest set, with caller-owned event storage.
pub struct Poller(Descriptor);

impl Poller {
    pub fn new() -> Result<Self, Errno> {
        Ok(Self(Descriptor(sys::epoll_create1(EPOLL_CLOEXEC)?)))
    }

    /// Borrow the epoll descriptor to watch this interest set in an outer reactor.
    pub fn descriptor(&self) -> FileDescriptor {
        self.0.0
    }

    /// Register a borrowed descriptor and an opaque caller-chosen token.
    pub fn add(&self, fd: FileDescriptor, token: u64, events: u32) -> Result<(), Errno> {
        let event = Event {
            events,
            data: token,
        };
        // SAFETY: event remains initialized and readable for the entire call.
        unsafe { sys::epoll_ctl(self.0.0, EPOLL_CTL_ADD, fd, &event) }
    }

    pub fn modify(&self, fd: FileDescriptor, token: u64, events: u32) -> Result<(), Errno> {
        let event = Event {
            events,
            data: token,
        };
        // SAFETY: event remains initialized and readable for the entire call.
        unsafe { sys::epoll_ctl(self.0.0, EPOLL_CTL_MOD, fd, &event) }
    }

    pub fn remove(&self, fd: FileDescriptor) -> Result<(), Errno> {
        // SAFETY: EPOLL_CTL_DEL ignores the event pointer.
        unsafe { sys::epoll_ctl(self.0.0, EPOLL_CTL_DEL, fd, ptr::null()) }
    }

    /// Return up to events.len() ready descriptors. A zero timeout never blocks;
    /// EINTR is returned so the caller can recompute its timer deadline.
    pub fn wait(&self, events: &mut [Event], timeout_ms: i32) -> Result<usize, Errno> {
        let count = i32::try_from(events.len()).map_err(|_| Errno::EINVAL)?;
        if count == 0 {
            return Err(Errno::EINVAL);
        }
        // SAFETY: events is correctly aligned writable storage for count kernel
        // events. A null signal mask leaves the process signal mask unchanged.
        unsafe {
            sys::epoll_pwait(
                self.0.0,
                events.as_mut_ptr(),
                count,
                timeout_ms,
                ptr::null(),
                0,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};
    use std::time::Duration;

    fn connected() -> (TcpSocket, std::net::TcpStream, Poller) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client =
            TcpSocket::connect([127, 0, 0, 1], listener.local_addr().unwrap().port()).unwrap();
        let poller = Poller::new().unwrap();
        poller
            .add(client.descriptor(), 42, EPOLLIN | EPOLLOUT)
            .unwrap();
        let mut events = [Event { events: 0, data: 0 }];
        assert_eq!(poller.wait(&mut events, 1000), Ok(1));
        let token = events[0].data;
        assert_eq!(token, 42);
        client.finish_connect().unwrap();
        let (server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        (client, server, poller)
    }

    #[test]
    fn nonblocking_io_and_half_close_use_real_tcp() {
        let (mut client, mut server, poller) = connected();
        let mut bytes = [0; 4];
        assert_eq!(client.receive(&mut bytes), Err(Errno::EAGAIN));
        assert_eq!(client.receive(&mut []), Err(Errno::EINVAL));
        assert_eq!(client.send(b"ping"), Ok(4));
        client.shutdown_write().unwrap();
        server.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"ping");
        assert_eq!(server.read(&mut bytes).unwrap(), 0);
        server.write_all(b"pong").unwrap();
        server.shutdown(Shutdown::Write).unwrap();
        poller.modify(client.descriptor(), 43, EPOLLIN).unwrap();
        let mut events = [Event { events: 0, data: 0 }];
        assert_eq!(poller.wait(&mut events, 1000), Ok(1));
        assert_eq!(client.receive(&mut bytes), Ok(4));
        assert_eq!(&bytes, b"pong");
        assert_eq!(poller.wait(&mut events, 1000), Ok(1));
        assert_eq!(client.receive(&mut bytes), Ok(0));
        assert_eq!(client.send(b"x"), Err(Errno::EPIPE));
        poller.remove(client.descriptor()).unwrap();
        assert_eq!(poller.wait(&mut events, 0), Ok(0));
    }

    #[test]
    fn refused_connect_is_not_reported_as_success() {
        // Shutting down a listener stops accepting without releasing its port.
        let reserved = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = reserved.local_addr().unwrap().port();
        use std::os::fd::AsRawFd;
        sys::shutdown(reserved.as_raw_fd(), SHUT_RD).unwrap();
        let mut client = match TcpSocket::connect([127, 0, 0, 1], port) {
            Err(Errno::ECONNREFUSED) => return,
            Ok(client) => client,
            Err(error) => panic!("unexpected connect error: {error:?}"),
        };
        let poller = Poller::new().unwrap();
        poller.add(client.descriptor(), 0, EPOLLOUT).unwrap();
        let mut events = [Event { events: 0, data: 0 }];
        assert_eq!(poller.wait(&mut events, 1000), Ok(1));
        assert_eq!(client.finish_connect(), Err(Errno::ECONNREFUSED));
        assert!(!client.is_connected());
    }

    #[test]
    fn dropping_a_socket_closes_the_peer() {
        let (client, mut server, _poller) = connected();
        drop(client);
        assert_eq!(server.read(&mut [0; 1]).unwrap(), 0);
    }
}
