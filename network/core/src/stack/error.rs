//! Small ICMP errors for admitted UDP flows. Policy denial remains silent.
use super::{
    frame::MAX_FRAME_LEN,
    netstack::{GATEWAY_IP, GATEWAY_MAC, GATEWAY_V6},
    FlowKey,
};
use smoltcp::{phy::ChecksumCapabilities, wire::*};

#[derive(Clone, Copy, Debug)]
pub enum Failure {
    Port,
    Unreachable,
    TooBig(u32),
}

#[derive(Clone, Copy)]
pub struct UdpError {
    pub key: FlowKey,
    pub mac: EthernetAddress,
    pub udp: [u8; 8],
    pub failure: Failure,
}
impl UdpError {
    pub fn emit(self, out: &mut [u8; MAX_FRAME_LEN]) -> usize {
        let caps = ChecksumCapabilities::default();
        out[..110].fill(0);
        let (len, ipv6) = match (self.key.src_addr, self.key.dst_addr) {
            (IpAddress::Ipv4(src), IpAddress::Ipv4(dst)) => {
                Ipv4Repr {
                    src_addr: GATEWAY_IP,
                    dst_addr: src,
                    next_header: IpProtocol::Icmp,
                    payload_len: 36,
                    hop_limit: 64,
                }
                .emit(&mut Ipv4Packet::new_unchecked(&mut out[14..70]), &caps);
                out[34] = 3;
                out[35] = match self.failure {
                    Failure::Port => 3,
                    Failure::Unreachable => 1,
                    Failure::TooBig(_) => 4,
                };
                if let Failure::TooBig(mtu) = self.failure {
                    out[40..42].copy_from_slice(&(mtu.min(65535) as u16).to_be_bytes());
                }
                Ipv4Repr {
                    src_addr: src,
                    dst_addr: dst,
                    next_header: IpProtocol::Udp,
                    payload_len: u16::from_be_bytes([self.udp[4], self.udp[5]]) as usize,
                    hop_limit: 64,
                }
                .emit(&mut Ipv4Packet::new_unchecked(&mut out[42..70]), &caps);
                out[62..70].copy_from_slice(&self.udp);
                Icmpv4Packet::new_unchecked(&mut out[34..70]).fill_checksum();
                (70, false)
            }
            (IpAddress::Ipv6(src), IpAddress::Ipv6(dst)) => {
                Ipv6Repr {
                    src_addr: GATEWAY_V6,
                    dst_addr: src,
                    next_header: IpProtocol::Icmpv6,
                    payload_len: 56,
                    hop_limit: 64,
                }
                .emit(&mut Ipv6Packet::new_unchecked(&mut out[14..110]));
                out[54] = if matches!(self.failure, Failure::TooBig(_)) {
                    2
                } else {
                    1
                };
                out[55] = if matches!(self.failure, Failure::Port) {
                    4
                } else {
                    0
                };
                if let Failure::TooBig(mtu) = self.failure {
                    out[58..62].copy_from_slice(&mtu.to_be_bytes());
                }
                Ipv6Repr {
                    src_addr: src,
                    dst_addr: dst,
                    next_header: IpProtocol::Udp,
                    payload_len: u16::from_be_bytes([self.udp[4], self.udp[5]]) as usize,
                    hop_limit: 64,
                }
                .emit(&mut Ipv6Packet::new_unchecked(&mut out[62..110]));
                out[102..110].copy_from_slice(&self.udp);
                Icmpv6Packet::new_unchecked(&mut out[54..110]).fill_checksum(&GATEWAY_V6, &src);
                (110, true)
            }
            _ => return 0,
        };
        EthernetRepr {
            src_addr: GATEWAY_MAC,
            dst_addr: self.mac,
            ethertype: if ipv6 {
                EthernetProtocol::Ipv6
            } else {
                EthernetProtocol::Ipv4
            },
        }
        .emit(&mut EthernetFrame::new_unchecked(&mut out[..len]));
        len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mtu_errors_include_transport_quote_and_valid_checksums() {
        for ipv6 in [false, true] {
            let key = FlowKey {
                protocol: super::super::Protocol::Udp,
                src_addr: if ipv6 { "fd00:7664::2" } else { "10.0.0.2" }
                    .parse()
                    .unwrap(),
                dst_addr: if ipv6 { "2001:db8::1" } else { "192.0.2.1" }
                    .parse()
                    .unwrap(),
                src_port: 1000,
                dst_port: 2000,
            };
            let error = UdpError {
                key,
                mac: EthernetAddress([2, 0, 0, 0, 0, 2]),
                udp: [3, 232, 7, 208, 0, 16, 0, 0],
                failure: Failure::TooBig(1280),
            };
            let mut frame = [0; MAX_FRAME_LEN];
            let len = error.emit(&mut frame);
            if ipv6 {
                let ip = Ipv6Packet::new_checked(&frame[14..len]).unwrap();
                let icmp = Icmpv6Packet::new_checked(&frame[54..len]).unwrap();
                assert!(icmp.verify_checksum(&ip.src_addr(), &ip.dst_addr()));
                assert_eq!(icmp.pkt_too_big_mtu(), 1280);
                assert_eq!(&frame[len - 8..len], &error.udp);
            } else {
                let ip = Ipv4Packet::new_checked(&frame[14..len]).unwrap();
                let icmp = Icmpv4Packet::new_checked(&frame[34..len]).unwrap();
                assert!(ip.verify_checksum() && icmp.verify_checksum());
                assert_eq!(icmp.msg_code(), 4);
                assert_eq!(&frame[40..42], &1280u16.to_be_bytes());
                assert_eq!(&frame[len - 8..len], &error.udp);
            }
        }
    }
}
