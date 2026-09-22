//! Address forms supported by the private link and host transport.
use super::netstack::LINK_CIDR;
use smoltcp::wire::{IpAddress, Ipv4Address};

/// IPv4 unicast excludes both limited and private-link directed broadcasts.
pub fn unicast_ipv4(ip: Ipv4Address) -> bool {
    !(ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || LINK_CIDR.broadcast() == Some(ip))
}

/// Guest sources are usable host addresses other than the gateway.
pub fn guest_ipv4(ip: Ipv4Address) -> bool {
    unicast_ipv4(ip)
        && LINK_CIDR.contains_addr(&ip)
        && ip != LINK_CIDR.network().address()
        && ip != LINK_CIDR.address()
}

/// Validate the host-facing address, including IPv4-mapped IPv6 destinations.
/// Gateway aliases and loopback remain valid forms; policy controls their use.
pub fn unicast_destination(ip: IpAddress) -> bool {
    match crate::filter::canonical(ip) {
        IpAddress::Ipv4(ip) => unicast_ipv4(ip),
        IpAddress::Ipv6(ip) => !ip.is_unspecified() && !ip.is_multicast(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_sources_follow_the_private_link_host_range() {
        for (ip, expected) in [
            ("10.0.0.2", true),
            ("10.0.0.254", true),
            ("10.0.0.0", false),
            ("10.0.0.1", false),
            ("10.0.0.255", false),
            ("192.0.2.1", false),
            ("0.0.0.0", false),
            ("224.0.0.5", false),
            ("255.255.255.255", false),
        ] {
            assert_eq!(guest_ipv4(ip.parse().unwrap()), expected, "{ip}");
        }
    }

    #[test]
    fn mapped_destinations_have_the_same_validity_as_ipv4() {
        for (ip, expected) in [
            ("192.0.2.1", true),
            ("127.0.0.1", true),
            ("10.0.0.1", true),
            ("0.0.0.0", false),
            ("224.0.0.5", false),
            ("255.255.255.255", false),
            ("10.0.0.255", false),
        ] {
            let v4 = ip.parse::<Ipv4Address>().unwrap();
            assert_eq!(unicast_destination(v4.into()), expected, "{ip}");
            assert_eq!(
                unicast_destination(v4.to_ipv6_mapped().into()),
                expected,
                "mapped {ip}"
            );
        }
    }
}
