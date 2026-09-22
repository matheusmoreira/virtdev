//! One lease on the private VM link (RFC 2131/2132). No host socket is used.
//! DHCP is a local configuration exchange, independent of egress admission.

use smoltcp::phy::ChecksumCapabilities;
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, EthernetRepr, IpProtocol, Ipv4Address,
    Ipv4Packet, Ipv4Repr, UdpPacket, UdpRepr,
};

use super::frame::LINK_MTU;
use super::netstack::{GATEWAY_IP, GATEWAY_MAC, GUEST_IP};

const LEASE: u32 = 3600;

#[derive(Clone, Copy, Eq, PartialEq)]
struct Client {
    mac: EthernetAddress,
    id: [u8; 255],
    id_len: usize,
}

pub(super) struct Server {
    lease: Option<(Client, Instant)>,
    declined_until: Instant,
}

impl Server {
    pub const fn new() -> Self {
        Self {
            lease: None,
            declined_until: Instant::ZERO,
        }
    }

    /// A complete reply, if needed. Parsing and storage are bounded by one
    /// Ethernet frame. Relays, option overload and ambiguous options fail closed.
    pub fn reply(&mut self, now: Instant, frame: &[u8], out: &mut [u8]) -> Option<usize> {
        let caps = ChecksumCapabilities::default();
        let eth = EthernetFrame::new_checked(frame).ok()?;
        if eth.ethertype() != EthernetProtocol::Ipv4
            || !eth.src_addr().is_unicast()
            || ![GATEWAY_MAC, EthernetAddress::BROADCAST].contains(&eth.dst_addr())
        {
            return None;
        }
        let packet = Ipv4Packet::new_checked(eth.payload()).ok()?;
        if packet.header_len() != 20 {
            return None;
        }
        let ip = Ipv4Repr::parse(&packet, &caps).ok()?;
        if ip.next_header != IpProtocol::Udp
            || ![Ipv4Address::UNSPECIFIED, GUEST_IP].contains(&ip.src_addr)
            || ![Ipv4Address::BROADCAST, GATEWAY_IP].contains(&ip.dst_addr)
        {
            return None;
        }
        let udp = UdpPacket::new_checked(packet.payload()).ok()?;
        let repr = UdpRepr::parse(&udp, &ip.src_addr.into(), &ip.dst_addr.into(), &caps).ok()?;
        if repr.src_port != 68 || repr.dst_port != 67 {
            return None;
        }
        let data = udp.payload();
        if data.len() < 240
            || data[..4] != [1, 1, 6, 0]
            || data[24..28] != [0; 4]
            || data[28..34] != eth.src_addr().0
            || data[236..240] != [99, 130, 83, 99]
        {
            return None;
        }
        let ciaddr = Ipv4Address::new(data[12], data[13], data[14], data[15]);
        if ciaddr != ip.src_addr {
            return None;
        }
        let mut client = Client {
            mac: eth.src_addr(),
            id: [0; 255],
            id_len: 0,
        };
        let mut message = None;
        let mut requested = None;
        let mut server = None;
        let mut ended = false;
        let mut options = &data[240..];
        while let Some((&kind, rest)) = options.split_first() {
            options = rest;
            if kind == 0 {
                continue;
            }
            if kind == 255 {
                ended = true;
                break;
            }
            let (&len, rest) = options.split_first()?;
            let value = rest.get(..usize::from(len))?;
            options = &rest[usize::from(len)..];
            match kind {
                53 if len == 1 && message.is_none() => message = Some(value[0]),
                50 if len == 4 && requested.is_none() => requested = Some(value),
                54 if len == 4 && server.is_none() => server = Some(value),
                61 if len >= 2 && client.id_len == 0 => {
                    client.id_len = usize::from(len);
                    client.id[..client.id_len].copy_from_slice(value);
                }
                50 | 52 | 53 | 54 | 61 => return None,
                _ => {}
            }
        }
        if !ended || server.is_some_and(|s| s != GATEWAY_IP.octets()) {
            return None;
        }
        if self.lease.is_some_and(|(_, until)| now >= until) {
            self.lease = None;
        }
        let owner = self.lease.is_none_or(|(owner, _)| owner == client);
        let available = owner && now >= self.declined_until;
        let message = message?;
        let response = match message {
            1 if available && ciaddr.is_unspecified() && server.is_none() => 2,
            3 => {
                // SELECTING/INIT-REBOOT use option 50; RENEWING/REBINDING
                // use ciaddr. Never acknowledge an ambiguous combination.
                let valid = if ciaddr.is_unspecified() {
                    requested == Some(&GUEST_IP.octets()[..])
                } else {
                    requested.is_none() && server.is_none() && ciaddr == GUEST_IP
                };
                if valid && available {
                    self.lease = Some((client, now + Duration::from_secs(u64::from(LEASE))));
                    5
                } else {
                    6
                }
            }
            4 if owner && requested == Some(&GUEST_IP.octets()[..]) && server.is_some() => {
                self.lease = None;
                self.declined_until = now + Duration::from_secs(10);
                return Some(0);
            }
            7 if owner && ciaddr == GUEST_IP && server.is_some() => {
                self.lease = None;
                return Some(0);
            }
            8 if ciaddr == GUEST_IP && requested.is_none() => 5,
            _ => return None,
        };
        let broadcast = response == 6 || data[10] & 0x80 != 0;
        let dst = if broadcast {
            Ipv4Address::BROADCAST
        } else {
            GUEST_IP
        };
        let mut body = [0u8; 548];
        body[..4].copy_from_slice(&[2, 1, 6, 0]);
        body[4..8].copy_from_slice(&data[4..8]);
        body[10..12].copy_from_slice(&data[10..12]);
        body[12..16].copy_from_slice(&ciaddr.octets());
        if response != 6 && message != 8 {
            body[16..20].copy_from_slice(&GUEST_IP.octets());
        }
        body[28..34].copy_from_slice(&client.mac.0);
        body[236..240].copy_from_slice(&[99, 130, 83, 99]);
        let mut len = 240;
        let mut option = |kind: u8, bytes: &[u8]| {
            body[len] = kind;
            body[len + 1] = bytes.len() as u8;
            body[len + 2..len + 2 + bytes.len()].copy_from_slice(bytes);
            len += bytes.len() + 2;
        };
        option(53, &[response]);
        option(54, &GATEWAY_IP.octets());
        if client.id_len != 0 {
            option(61, &client.id[..client.id_len]);
        }
        if response != 6 {
            option(1, &[255, 255, 255, 0]);
            option(3, &GATEWAY_IP.octets());
            option(26, &(LINK_MTU as u16).to_be_bytes());
            if message != 8 {
                option(51, &LEASE.to_be_bytes());
                option(58, &(LEASE / 2).to_be_bytes());
                option(59, &(LEASE * 7 / 8).to_be_bytes());
            }
        }
        body[len] = 255;
        len = (len + 1).max(300);
        let ethernet = EthernetRepr {
            src_addr: GATEWAY_MAC,
            dst_addr: if broadcast {
                EthernetAddress::BROADCAST
            } else {
                client.mac
            },
            ethertype: EthernetProtocol::Ipv4,
        };
        let ip = Ipv4Repr {
            src_addr: GATEWAY_IP,
            dst_addr: dst,
            next_header: IpProtocol::Udp,
            payload_len: 8 + len,
            hop_limit: 64,
        };
        let total = 14 + 20 + 8 + len;
        let out = out.get_mut(..total)?;
        ethernet.emit(&mut EthernetFrame::new_unchecked(&mut out[..]));
        ip.emit(&mut Ipv4Packet::new_unchecked(&mut out[14..]), &caps);
        UdpRepr {
            src_port: 67,
            dst_port: 68,
        }
        .emit(
            &mut UdpPacket::new_unchecked(&mut out[34..]),
            &GATEWAY_IP.into(),
            &dst.into(),
            len,
            |bytes| bytes.copy_from_slice(&body[..len]),
            &caps,
        );
        Some(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stack::netstack::{IngestOutcome, NetStack};
    use crate::stack::LoadError;

    fn request(
        mac: EthernetAddress,
        source: Ipv4Address,
        target: Ipv4Address,
        options: &[u8],
    ) -> Vec<u8> {
        let mut body = vec![0; 240];
        body[..4].copy_from_slice(&[1, 1, 6, 0]);
        body[4..8].copy_from_slice(&[1, 2, 3, 4]);
        body[10] = 0x80;
        body[12..16].copy_from_slice(&source.octets());
        body[28..34].copy_from_slice(&mac.0);
        body[236..240].copy_from_slice(&[99, 130, 83, 99]);
        body.extend_from_slice(options);
        let mut frame = vec![0; 42 + body.len()];
        EthernetRepr {
            src_addr: mac,
            dst_addr: EthernetAddress::BROADCAST,
            ethertype: EthernetProtocol::Ipv4,
        }
        .emit(&mut EthernetFrame::new_unchecked(&mut frame[..]));
        let caps = ChecksumCapabilities::default();
        Ipv4Repr {
            src_addr: source,
            dst_addr: target,
            next_header: IpProtocol::Udp,
            payload_len: 8 + body.len(),
            hop_limit: 64,
        }
        .emit(&mut Ipv4Packet::new_unchecked(&mut frame[14..]), &caps);
        UdpRepr {
            src_port: 68,
            dst_port: 67,
        }
        .emit(
            &mut UdpPacket::new_unchecked(&mut frame[34..]),
            &source.into(),
            &target.into(),
            body.len(),
            |b| b.copy_from_slice(&body),
            &caps,
        );
        frame
    }

    fn body(frame: &[u8]) -> &[u8] {
        let ip = Ipv4Packet::new_checked(&frame[14..]).unwrap();
        let udp = UdpPacket::new_checked(&frame[34..]).unwrap();
        assert!(ip.verify_checksum());
        assert!(udp.verify_checksum(&ip.src_addr().into(), &ip.dst_addr().into()));
        assert_eq!(ip.src_addr(), GATEWAY_IP);
        assert_eq!(udp.src_port(), 67);
        assert_eq!(udp.dst_port(), 68);
        let reply = udp.payload();
        assert_eq!(&reply[..4], &[2, 1, 6, 0], "server must send BOOTREPLY");
        assert_eq!(&reply[4..8], &[1, 2, 3, 4]);
        assert_eq!(&reply[24..28], &[0; 4], "no relay");
        assert_eq!(&reply[28..34], &MAC.0);
        assert_eq!(&reply[236..240], &[99, 130, 83, 99]);
        assert_eq!(option(reply, 54), Some(&GATEWAY_IP.octets()[..]));
        &frame[42..]
    }

    fn option(body: &[u8], kind: u8) -> Option<&[u8]> {
        let mut bytes = &body[240..];
        while bytes[0] != 255 {
            let len = usize::from(bytes[1]);
            if bytes[0] == kind {
                return Some(&bytes[2..2 + len]);
            }
            bytes = &bytes[2 + len..];
        }
        None
    }

    const MAC: EthernetAddress = EthernetAddress([2, 0, 0, 0, 0, 2]);
    const DISCOVER: &[u8] = &[53, 1, 1, 61, 3, 1, 2, 3, 255];
    const REQUEST: &[u8] = &[
        53, 1, 3, 50, 4, 10, 0, 0, 2, 54, 4, 10, 0, 0, 1, 61, 3, 1, 2, 3, 255,
    ];

    #[test]
    fn lease_offer_request_renew_release_and_expiry() {
        let mut server = Server::new();
        let mut out = [0; 1514];
        let discover = request(
            MAC,
            Ipv4Address::UNSPECIFIED,
            Ipv4Address::BROADCAST,
            DISCOVER,
        );
        let len = server.reply(Instant::ZERO, &discover, &mut out).unwrap();
        let reply = body(&out[..len]);
        assert_eq!(option(reply, 53), Some(&[2][..]));
        assert_eq!(&reply[4..8], &[1, 2, 3, 4]);
        assert_eq!(&reply[16..20], &GUEST_IP.octets());
        assert_eq!(option(reply, 1), Some(&[255, 255, 255, 0][..]));
        assert_eq!(option(reply, 3), Some(&GATEWAY_IP.octets()[..]));
        assert_eq!(option(reply, 26), Some(&1500u16.to_be_bytes()[..]));
        assert_eq!(option(reply, 51), Some(&LEASE.to_be_bytes()[..]));
        assert_eq!(option(reply, 58), Some(&(LEASE / 2).to_be_bytes()[..]));
        assert_eq!(option(reply, 59), Some(&(LEASE * 7 / 8).to_be_bytes()[..]));
        assert_eq!(option(reply, 61), Some(&[1, 2, 3][..]));
        let req = request(
            MAC,
            Ipv4Address::UNSPECIFIED,
            Ipv4Address::BROADCAST,
            REQUEST,
        );
        let len = server.reply(Instant::ZERO, &req, &mut out).unwrap();
        assert_eq!(option(body(&out[..len]), 53), Some(&[5][..]));
        let other = request(
            EthernetAddress([2, 0, 0, 0, 0, 3]),
            Ipv4Address::UNSPECIFIED,
            Ipv4Address::BROADCAST,
            DISCOVER,
        );
        assert!(server.reply(Instant::ZERO, &other, &mut out).is_none());
        let renew = request(MAC, GUEST_IP, GATEWAY_IP, &[53, 1, 3, 61, 3, 1, 2, 3, 255]);
        let len = server
            .reply(Instant::from_secs(100), &renew, &mut out)
            .unwrap();
        assert_eq!(option(body(&out[..len]), 53), Some(&[5][..]));
        assert!(server
            .reply(Instant::from_secs(3601), &other, &mut out)
            .is_none());
        assert!(server
            .reply(Instant::from_secs(3700), &other, &mut out)
            .is_some());
        server
            .reply(Instant::from_secs(3700), &req, &mut out)
            .unwrap();
        let release = request(
            MAC,
            GUEST_IP,
            GATEWAY_IP,
            &[53, 1, 7, 54, 4, 10, 0, 0, 1, 61, 3, 1, 2, 3, 255],
        );
        assert_eq!(
            server.reply(Instant::from_secs(3701), &release, &mut out),
            Some(0)
        );
        assert!(server
            .reply(Instant::from_secs(3701), &other, &mut out)
            .is_some());
    }

    #[test]
    fn malformed_external_and_ambiguous_requests_cannot_configure_a_lease() {
        let mut server = Server::new();
        let mut out = [0; 1514];
        let valid = request(
            MAC,
            Ipv4Address::UNSPECIFIED,
            Ipv4Address::BROADCAST,
            DISCOVER,
        );
        let mut with_ip_options = valid.clone();
        with_ip_options.splice(34..34, [1; 4]);
        let mut ip = Ipv4Packet::new_unchecked(&mut with_ip_options[14..]);
        ip.set_header_len(24);
        ip.set_total_len(ip.total_len() + 4);
        ip.fill_checksum();
        assert!(server
            .reply(Instant::ZERO, &with_ip_options, &mut out)
            .is_none());
        for len in 0..valid.len() {
            assert!(server
                .reply(Instant::ZERO, &valid[..len], &mut out)
                .is_none());
        }
        for options in [
            &[53, 1, 1, 53, 1, 3, 255][..],
            &[53, 1, 1, 61, 9, 0, 255][..],
            &[53, 1, 1, 52, 1, 3, 255][..],
            &[53, 1, 1, 54, 4, 10, 0, 0, 99, 255][..],
        ] {
            let frame = request(
                MAC,
                Ipv4Address::UNSPECIFIED,
                Ipv4Address::BROADCAST,
                options,
            );
            assert!(server.reply(Instant::ZERO, &frame, &mut out).is_none());
        }
        let external = request(
            MAC,
            Ipv4Address::UNSPECIFIED,
            Ipv4Address::new(192, 0, 2, 1),
            DISCOVER,
        );
        assert!(server.reply(Instant::ZERO, &external, &mut out).is_none());
        let wrong = request(
            MAC,
            Ipv4Address::UNSPECIFIED,
            Ipv4Address::BROADCAST,
            &[53, 1, 3, 50, 4, 10, 0, 0, 99, 255],
        );
        let len = server.reply(Instant::ZERO, &wrong, &mut out).unwrap();
        assert_eq!(option(body(&out[..len]), 53), Some(&[6][..]));
    }

    #[test]
    fn local_dhcp_uses_shared_bounded_output_without_admission() {
        let frame = request(
            MAC,
            Ipv4Address::UNSPECIFIED,
            Ipv4Address::BROADCAST,
            DISCOVER,
        );
        let mut stack = NetStack::new(Instant::ZERO);
        assert_eq!(
            stack.ingest(Instant::ZERO, &frame, |_| panic!("DHCP is local")),
            Ok(IngestOutcome::Queued)
        );
        let offer = stack.outbound().unwrap().to_vec();
        assert_eq!(option(body(&offer), 53), Some(&[2][..]));
        assert_eq!(
            stack.ingest(Instant::ZERO, &frame, |_| false),
            Err(LoadError::Occupied)
        );
        assert_eq!(stack.outbound().unwrap(), offer);
        stack.clear_outbound();
        assert_eq!(
            stack.ingest(Instant::ZERO, &frame, |_| false),
            Ok(IngestOutcome::Queued)
        );
    }
}
