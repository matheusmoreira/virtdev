//! Zone admission. Host classification must come from the host's routing state.
use crate::stack::{FlowKey, Protocol};
use smoltcp::wire::IpAddress;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Zone {
    None,
    Wan,
    Lan,
    Full,
}
impl core::str::FromStr for Zone {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "none" => Ok(Self::None),
            "wan" => Ok(Self::Wan),
            "lan" => Ok(Self::Lan),
            "full" => Ok(Self::Full),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostPort {
    pub protocol: Protocol,
    pub port: u16,
}

pub struct Policy {
    pub base: Zone,
    ports: [Option<HostPort>; 128],
    count: usize,
}
impl Policy {
    pub const fn new(base: Zone) -> Self {
        Self {
            base,
            ports: [None; 128],
            count: 0,
        }
    }
    pub fn add_port(&mut self, rule: HostPort) -> Result<(), ()> {
        if rule.port == 0
            || !matches!(rule.protocol, Protocol::Tcp | Protocol::Udp)
            || self.count == self.ports.len()
            || self.ports[..self.count].contains(&Some(rule))
        {
            return Err(());
        }
        self.ports[self.count] = Some(rule);
        self.count += 1;
        Ok(())
    }
    pub fn hostmap(&self) -> bool {
        self.count != 0
    }
    /// Preserve the existing built-in zones' disabled host-loopback map. A
    /// custom zone with host holes enables that map, then applies the same base.
    pub fn allows(&self, key: &FlowKey, host: bool) -> bool {
        if !crate::stack::address::unicast_destination(key.dst_addr)
            || (loopback(host_destination(key.dst_addr)) && !self.hostmap())
        {
            return false;
        }
        if host
            && self.ports[..self.count].contains(&Some(HostPort {
                protocol: key.protocol,
                port: key.dst_port,
            }))
        {
            return true;
        }
        match self.base {
            Zone::None => false,
            Zone::Wan => !host && !lan(key.dst_addr),
            Zone::Lan => host || lan(key.dst_addr),
            Zone::Full => true,
        }
    }
}

pub fn canonical(ip: IpAddress) -> IpAddress {
    match ip {
        IpAddress::Ipv6(ip) => ip
            .to_ipv4_mapped()
            .map_or(IpAddress::Ipv6(ip), IpAddress::Ipv4),
        other => other,
    }
}

/// Gateway aliases expose host loopback only through the policy's host map.
pub fn host_destination(ip: IpAddress) -> IpAddress {
    use crate::stack::netstack::{GATEWAY_IP, GATEWAY_V6, LINK_LOCAL_V6};
    use smoltcp::wire::{Ipv4Address, Ipv6Address};
    let ip = canonical(ip);
    if ip == GATEWAY_IP.into() {
        Ipv4Address::LOCALHOST.into()
    } else if ip == GATEWAY_V6.into() || ip == LINK_LOCAL_V6.into() {
        Ipv6Address::LOCALHOST.into()
    } else {
        ip
    }
}

pub fn loopback(ip: IpAddress) -> bool {
    match canonical(ip) {
        IpAddress::Ipv4(ip) => ip.is_loopback(),
        IpAddress::Ipv6(ip) => ip.is_loopback(),
    }
}

/// The public zone policy's explicit LAN ranges. Host-local destinations also
/// count as LAN, including publicly numbered host interfaces.
pub fn lan(ip: IpAddress) -> bool {
    match canonical(ip) {
        IpAddress::Ipv4(ip) => {
            let b = ip.octets();
            ip.is_private()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_broadcast()
                || (b[0] == 100 && b[1] & 0xc0 == 64)
        }
        IpAddress::Ipv6(ip) => {
            let b = ip.octets();
            b[0] & 0xfe == 0xfc || (b[0] == 0xfe && b[1] & 0xc0 == 0x80) || ip.is_multicast()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(ip: &str, protocol: Protocol, port: u16) -> FlowKey {
        FlowKey {
            protocol,
            src_addr: "10.0.0.2".parse().unwrap(),
            src_port: 40000,
            dst_addr: ip.parse().unwrap(),
            dst_port: port,
        }
    }
    #[test]
    fn zone_matrix_includes_public_host_and_protocol_specific_holes() {
        for ip in [
            "192.168.1.1",
            "100.64.1.1",
            "169.254.1.1",
            "fd12::1",
            "fe80::2",
        ] {
            for proto in [Protocol::Tcp, Protocol::Udp, Protocol::Icmp] {
                let k = key(ip, proto, 443);
                assert!(!Policy::new(Zone::None).allows(&k, false));
                assert!(!Policy::new(Zone::Wan).allows(&k, false));
                assert!(Policy::new(Zone::Lan).allows(&k, false));
                assert!(Policy::new(Zone::Full).allows(&k, false));
            }
        }
        for ip in ["8.8.8.8", "2606:4700:4700::1111"] {
            let k = key(ip, Protocol::Tcp, 443);
            assert!(Policy::new(Zone::Wan).allows(&k, false));
            assert!(
                !Policy::new(Zone::Wan).allows(&k, true),
                "public host is still host"
            );
            assert!(!Policy::new(Zone::Lan).allows(&k, false));
            assert!(Policy::new(Zone::Lan).allows(&k, true));
        }
        let mut custom = Policy::new(Zone::None);
        custom
            .add_port(HostPort {
                protocol: Protocol::Tcp,
                port: 8080,
            })
            .unwrap();
        assert!(custom.allows(&key("127.0.0.1", Protocol::Tcp, 8080), true));
        assert!(!custom.allows(&key("127.0.0.1", Protocol::Udp, 8080), true));
        assert!(!custom.allows(&key("127.0.0.1", Protocol::Tcp, 8081), true));
        assert!(!custom.allows(&key("8.8.8.8", Protocol::Tcp, 8080), false));
        for zone in [Zone::None, Zone::Wan, Zone::Lan, Zone::Full] {
            assert!(!Policy::new(zone).allows(&key("127.0.0.1", Protocol::Tcp, 8080), true));
        }
    }

    #[test]
    fn invalid_canonical_destinations_are_denied_in_every_zone() {
        for address in [
            "0.0.0.0",
            "::ffff:0.0.0.0",
            "::",
            "224.0.0.5",
            "::ffff:224.0.0.5",
            "255.255.255.255",
            "::ffff:255.255.255.255",
            "10.0.0.255",
            "::ffff:10.0.0.255",
            "ff02::1",
        ] {
            for zone in [Zone::None, Zone::Wan, Zone::Lan, Zone::Full] {
                for protocol in [Protocol::Tcp, Protocol::Udp, Protocol::Icmp] {
                    for host in [false, true] {
                        let k = key(address, protocol, 8080);
                        let mut policy = Policy::new(zone);
                        assert!(!policy.allows(&k, host), "{address} {zone:?} {protocol:?}");
                        policy
                            .add_port(HostPort {
                                protocol: Protocol::Tcp,
                                port: 8080,
                            })
                            .unwrap();
                        policy
                            .add_port(HostPort {
                                protocol: Protocol::Udp,
                                port: 8080,
                            })
                            .unwrap();
                        assert!(
                            !policy.allows(&k, host),
                            "custom {address} {zone:?} {protocol:?}"
                        );
                    }
                }
            }
        }
    }
}
