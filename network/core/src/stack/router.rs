//! IPv6 router advertisements on the private link, with bounded timer state.
use super::frame::LINK_MTU;
use super::netstack::{GATEWAY_MAC, GATEWAY_V6, LINK_LOCAL_V6};
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::*;

pub(super) struct Router {
    next: Option<Instant>,
    last: Option<Instant>,
}

impl Router {
    pub const fn new() -> Self {
        Self {
            next: None,
            last: None,
        }
    }

    pub fn solicit(&mut self, now: Instant, frame: &[u8]) -> bool {
        let Ok(eth) = EthernetFrame::new_checked(frame) else {
            return false;
        };
        if eth.ethertype() != EthernetProtocol::Ipv6 || !eth.src_addr().is_unicast() {
            return false;
        }
        let Ok(packet) = Ipv6Packet::new_checked(eth.payload()) else {
            return false;
        };
        let Ok(ip) = Ipv6Repr::parse(&packet) else {
            return false;
        };
        if ip.next_header != IpProtocol::Icmpv6
            || ip.hop_limit != 255
            || !(ip.src_addr.is_unspecified() || ip.src_addr.is_unicast_link_local())
            || ip.dst_addr != Ipv6Address::new(0xff02, 0, 0, 0, 0, 0, 0, 2)
            || eth.dst_addr() != EthernetAddress([0x33, 0x33, 0, 0, 0, 2])
        {
            return false;
        }
        let Ok(icmp) = Icmpv6Packet::new_checked(packet.payload()) else {
            return false;
        };
        let Ok(Icmpv6Repr::Ndisc(NdiscRepr::RouterSolicit { lladdr })) = Icmpv6Repr::parse(
            &ip.src_addr,
            &ip.dst_addr,
            &icmp,
            &ChecksumCapabilities::default(),
        ) else {
            return false;
        };
        if (ip.src_addr.is_unspecified() && lladdr.is_some())
            || lladdr.is_some_and(|mac| mac != eth.src_addr().into())
        {
            return false;
        }
        let earliest = self
            .last
            .map_or(now, |last| (last + Duration::from_secs(3)).max(now));
        self.next = Some(self.next.map_or(earliest, |next| next.min(earliest)));
        true
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.next
    }

    pub fn emit(&mut self, now: Instant, out: &mut [u8]) -> Option<usize> {
        if self.next.is_none_or(|next| next > now) {
            return None;
        }
        let dst = Ipv6Address::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
        let repr = Icmpv6Repr::Ndisc(NdiscRepr::RouterAdvert {
            hop_limit: 64,
            flags: NdiscRouterFlags::empty(),
            router_lifetime: Duration::from_secs(900),
            reachable_time: Duration::ZERO,
            retrans_time: Duration::ZERO,
            lladdr: Some(GATEWAY_MAC.into()),
            mtu: Some(LINK_MTU as u32),
            prefix_info: Some(NdiscPrefixInformation {
                prefix_len: 64,
                flags: NdiscPrefixInfoFlags::ON_LINK | NdiscPrefixInfoFlags::ADDRCONF,
                valid_lifetime: Duration::from_secs(86400),
                preferred_lifetime: Duration::from_secs(14400),
                prefix: Ipv6Address::from_octets({
                    let mut b = GATEWAY_V6.octets();
                    b[15] = 0;
                    b
                }),
            }),
        });
        let len = 54 + repr.buffer_len();
        let out = out.get_mut(..len)?;
        EthernetRepr {
            src_addr: GATEWAY_MAC,
            dst_addr: EthernetAddress([0x33, 0x33, 0, 0, 0, 1]),
            ethertype: EthernetProtocol::Ipv6,
        }
        .emit(&mut EthernetFrame::new_unchecked(&mut out[..]));
        Ipv6Repr {
            src_addr: LINK_LOCAL_V6,
            dst_addr: dst,
            next_header: IpProtocol::Icmpv6,
            payload_len: repr.buffer_len(),
            hop_limit: 255,
        }
        .emit(&mut Ipv6Packet::new_unchecked(&mut out[14..]));
        repr.emit(
            &LINK_LOCAL_V6,
            &dst,
            &mut Icmpv6Packet::new_unchecked(&mut out[54..]),
            &ChecksumCapabilities::default(),
        );
        self.last = Some(now);
        self.next = Some(now + Duration::from_secs(200));
        Some(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn solicitation_advertises_prefix_mtu_and_renews_without_a_new_solicitation() {
        let mut router = Router::new();
        let src = Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
        let dst = Ipv6Address::new(0xff02, 0, 0, 0, 0, 0, 0, 2);
        let mac = EthernetAddress([2, 0, 0, 0, 0, 2]);
        let repr = Icmpv6Repr::Ndisc(NdiscRepr::RouterSolicit {
            lladdr: Some(mac.into()),
        });
        let mut frame = vec![0; 54 + repr.buffer_len()];
        EthernetRepr {
            src_addr: mac,
            dst_addr: EthernetAddress([0x33, 0x33, 0, 0, 0, 2]),
            ethertype: EthernetProtocol::Ipv6,
        }
        .emit(&mut EthernetFrame::new_unchecked(&mut frame[..]));
        Ipv6Repr {
            src_addr: src,
            dst_addr: dst,
            next_header: IpProtocol::Icmpv6,
            payload_len: repr.buffer_len(),
            hop_limit: 255,
        }
        .emit(&mut Ipv6Packet::new_unchecked(&mut frame[14..]));
        repr.emit(
            &src,
            &dst,
            &mut Icmpv6Packet::new_unchecked(&mut frame[54..]),
            &ChecksumCapabilities::default(),
        );
        assert!(router.solicit(Instant::ZERO, &frame));
        let mut output = [0; 1514];
        let len = router.emit(Instant::ZERO, &mut output).unwrap();
        let ip = Ipv6Packet::new_checked(&output[14..len]).unwrap();
        assert_eq!(ip.hop_limit(), 255);
        assert_eq!(ip.src_addr(), LINK_LOCAL_V6);
        let packet = Icmpv6Packet::new_checked(ip.payload()).unwrap();
        let Icmpv6Repr::Ndisc(NdiscRepr::RouterAdvert {
            mtu,
            prefix_info,
            router_lifetime,
            ..
        }) = Icmpv6Repr::parse(
            &ip.src_addr(),
            &ip.dst_addr(),
            &packet,
            &ChecksumCapabilities::default(),
        )
        .unwrap()
        else {
            panic!("expected advertisement")
        };
        assert_eq!(mtu, Some(1500));
        assert_eq!(prefix_info.unwrap().prefix_len, 64);
        assert_eq!(router_lifetime, Duration::from_secs(900));
        assert!(router.solicit(Instant::ZERO, &frame));
        assert!(router.emit(Instant::ZERO, &mut output).is_none());
        assert!(router.emit(Instant::from_secs(3), &mut output).is_some());
        assert!(router.emit(Instant::from_secs(203), &mut output).is_some());
        frame[21] = 64;
        assert!(!router.solicit(Instant::from_secs(204), &frame));
    }
}
