//! Bounded IP datagrams and fragment assembly, independent of host I/O.
use super::address::{guest_ipv4, unicast_destination};
use super::frame::{
    IPV4_FRAGMENT_PAYLOAD_LEN, IPV4_PAYLOAD_LEN, IPV6_FRAGMENT_PAYLOAD_LEN, IPV6_PAYLOAD_LEN,
    MAX_FRAME_LEN,
};
use super::netstack::{GATEWAY_IP, GATEWAY_MAC};
use super::{FlowKey, Protocol};
use core::result::Result;
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::*;

pub const MAX_DATAGRAM: usize = 65535;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Identity {
    pub src: IpAddress,
    pub dst: IpAddress,
    pub mac: EthernetAddress,
    pub id: u32,
}

pub struct Part<'a> {
    pub identity: Identity,
    pub offset: usize,
    pub more: bool,
    pub fragmented: bool,
    pub dont_fragment: bool,
    pub data: &'a [u8],
}

/// Only UDP is consumed here. DHCP is returned to the local interface service.
/// Malformed UDP is consumed as an error and cannot fall through to TCP.
pub fn parse(frame: &[u8]) -> Result<Option<Part<'_>>, ()> {
    let eth = EthernetFrame::new_checked(frame).map_err(|_| ())?;
    let (src, dst, id, offset, more, fragmented, dont_fragment, data): (
        IpAddress,
        IpAddress,
        u32,
        usize,
        bool,
        bool,
        bool,
        &[u8],
    ) = match eth.ethertype() {
        EthernetProtocol::Ipv4 => {
            let ip = Ipv4Packet::new_checked(eth.payload()).map_err(|_| ())?;
            if ip.next_header() != IpProtocol::Udp {
                return Ok(None);
            }
            if ip.version() != 4 || !ip.verify_checksum() || ip.header_len() != 20 {
                return Err(());
            }
            if ip.dont_frag() && (ip.more_frags() || ip.frag_offset() != 0) {
                return Err(());
            }
            let data = &eth.payload()[20..usize::from(ip.total_len())];
            if !ip.more_frags()
                && ip.frag_offset() == 0
                && data.len() >= 8
                && data[..4] == [0, 68, 0, 67]
                && [GATEWAY_IP, Ipv4Address::BROADCAST].contains(&ip.dst_addr())
            {
                return Ok(None);
            }
            if !guest_ipv4(ip.src_addr()) || !unicast_destination(ip.dst_addr().into()) {
                return Err(());
            }
            (
                ip.src_addr().into(),
                ip.dst_addr().into(),
                u32::from(ip.ident()),
                usize::from(ip.frag_offset()),
                ip.more_frags(),
                ip.more_frags() || ip.frag_offset() != 0,
                ip.dont_frag(),
                data,
            )
        }
        EthernetProtocol::Ipv6 => {
            let ip = Ipv6Packet::new_checked(eth.payload()).map_err(|_| ())?;
            let repr = Ipv6Repr::parse(&ip).map_err(|_| ())?;
            if !matches!(repr.next_header, IpProtocol::Udp | IpProtocol::Ipv6Frag) {
                return Ok(None);
            }
            if !super::inspect::guest_ipv6(repr.src_addr)
                || !unicast_destination(repr.dst_addr.into())
            {
                return Err(());
            }
            let data = &eth.payload()[40..40 + repr.payload_len];
            if repr.next_header == IpProtocol::Ipv6Frag {
                if data.len() < 8 || data[0] != 17 || data[1] != 0 || data[3] & 6 != 0 {
                    return Err(());
                }
                let offset = u16::from_be_bytes([data[2], data[3]]);
                (
                    repr.src_addr.into(),
                    repr.dst_addr.into(),
                    u32::from_be_bytes(data[4..8].try_into().unwrap()),
                    usize::from(offset & !7),
                    offset & 1 != 0,
                    offset & !7 != 0 || offset & 1 != 0,
                    false,
                    &data[8..],
                )
            } else {
                (
                    repr.src_addr.into(),
                    repr.dst_addr.into(),
                    0,
                    0,
                    false,
                    false,
                    true,
                    data,
                )
            }
        }
        _ => return Ok(None),
    };
    if eth.dst_addr() != GATEWAY_MAC || !eth.src_addr().is_unicast() {
        return Err(());
    }
    let limit = if matches!(src, IpAddress::Ipv4(_)) {
        MAX_DATAGRAM - 20
    } else {
        MAX_DATAGRAM
    };
    if offset + data.len() > limit
        || (fragmented && data.is_empty())
        || (more && data.len() % 8 != 0)
    {
        return Err(());
    }
    Ok(Some(Part {
        identity: Identity {
            src,
            dst,
            mac: eth.src_addr(),
            id,
        },
        offset,
        more,
        fragmented,
        dont_fragment,
        data,
    }))
}

pub fn udp_key(identity: Identity, data: &[u8]) -> Result<FlowKey, ()> {
    let packet = UdpPacket::new_checked(data).map_err(|_| ())?;
    if usize::from(packet.len()) != data.len() {
        return Err(());
    }
    let repr = UdpRepr::parse(
        &packet,
        &identity.src,
        &identity.dst,
        &ChecksumCapabilities::default(),
    )
    .map_err(|_| ())?;
    if repr.src_port == 0 || repr.dst_port == 0 {
        return Err(());
    }
    Ok(FlowKey {
        protocol: Protocol::Udp,
        src_addr: identity.src,
        src_port: repr.src_port,
        dst_addr: identity.dst,
        dst_port: repr.dst_port,
    })
}

/// One in-progress datagram per VM. Overlap aborts the assembly; competing
/// identities are dropped until completion/expiry. No partial payload is exposed.
pub struct Assembly {
    data: [u8; MAX_DATAGRAM],
    blocks: [u64; 128],
    identity: Option<Identity>,
    deadline: Instant,
    total: Option<usize>,
    received: usize,
    high: usize,
}

impl Default for Assembly {
    fn default() -> Self {
        Self::new()
    }
}
impl Assembly {
    pub const fn new() -> Self {
        Self {
            data: [0; MAX_DATAGRAM],
            blocks: [0; 128],
            identity: None,
            deadline: Instant::ZERO,
            total: None,
            received: 0,
            high: 0,
        }
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.identity.map(|_| self.deadline)
    }
    pub fn expire(&mut self, now: Instant) {
        if now >= self.deadline {
            self.identity = None;
        }
    }
    pub fn push<'a>(&'a mut self, now: Instant, part: &Part<'_>) -> Result<Option<&'a [u8]>, ()> {
        self.expire(now);
        if self.identity.is_none() {
            self.identity = Some(part.identity);
            self.deadline = now + Duration::from_secs(30);
            self.blocks.fill(0);
            self.total = None;
            self.received = 0;
            self.high = 0;
        }
        if self.identity != Some(part.identity) {
            return Err(());
        }
        let end = part.offset.checked_add(part.data.len()).ok_or(())?;
        if end > MAX_DATAGRAM
            || part.offset % 8 != 0
            || part.data.is_empty()
            || (part.more && part.data.len() % 8 != 0)
            || self.total.is_some_and(|n| end > n)
            || (!part.more && (self.total.is_some_and(|n| n != end) || self.high > end))
        {
            self.identity = None;
            return Err(());
        }
        for block in part.offset / 8..end.div_ceil(8) {
            if self.blocks[block / 64] & (1 << (block % 64)) != 0 {
                self.identity = None;
                return Err(());
            }
        }
        for block in part.offset / 8..end.div_ceil(8) {
            self.blocks[block / 64] |= 1 << (block % 64);
        }
        self.data[part.offset..end].copy_from_slice(part.data);
        self.received += part.data.len();
        self.high = self.high.max(end);
        if !part.more {
            self.total = Some(end);
        }
        if self.total == Some(self.received) {
            self.identity = None;
            Ok(Some(&self.data[..self.received]))
        } else {
            Ok(None)
        }
    }
}

/// Emits a complete UDP datagram as one or more Ethernet frames. The retained
/// payload is immutable until the final fragment has been queued by the caller.
pub struct Output {
    pub data: [u8; MAX_DATAGRAM],
    key: Option<FlowKey>,
    mac: EthernetAddress,
    len: usize,
    offset: usize,
    id: u32,
}
impl Default for Output {
    fn default() -> Self {
        Self::new()
    }
}
impl Output {
    pub const fn new() -> Self {
        Self {
            data: [0; MAX_DATAGRAM],
            key: None,
            mac: GATEWAY_MAC,
            len: 0,
            offset: 0,
            id: 0,
        }
    }
    pub fn pending(&self) -> bool {
        self.key.is_some()
    }
    pub fn start(
        &mut self,
        key: FlowKey,
        mac: EthernetAddress,
        payload_len: usize,
    ) -> Result<(), ()> {
        let limit = if matches!(key.src_addr, IpAddress::Ipv4(_)) {
            MAX_DATAGRAM - 28
        } else {
            MAX_DATAGRAM - 8
        };
        if self.pending()
            || payload_len > limit
            || key.protocol != Protocol::Udp
            || core::mem::discriminant(&key.src_addr) != core::mem::discriminant(&key.dst_addr)
        {
            return Err(());
        }
        self.len = payload_len + 8;
        self.offset = 0;
        self.id = self.id.wrapping_add(1);
        self.mac = mac;
        self.key = Some(key);
        let mut packet = UdpPacket::new_unchecked(&mut self.data[..self.len]);
        packet.set_src_port(key.dst_port);
        packet.set_dst_port(key.src_port);
        packet.set_len(self.len as u16);
        packet.fill_checksum(&key.dst_addr, &key.src_addr);
        Ok(())
    }
    pub fn emit(&mut self, frame: &mut [u8; MAX_FRAME_LEN]) -> Option<usize> {
        let key = self.key?;
        let fragmented = self.len
            > if matches!(key.src_addr, IpAddress::Ipv4(_)) {
                IPV4_PAYLOAD_LEN
            } else {
                IPV6_PAYLOAD_LEN
            };
        let capacity = if matches!(key.src_addr, IpAddress::Ipv4(_)) {
            if fragmented {
                IPV4_FRAGMENT_PAYLOAD_LEN
            } else {
                IPV4_PAYLOAD_LEN
            }
        } else if fragmented {
            IPV6_FRAGMENT_PAYLOAD_LEN
        } else {
            IPV6_PAYLOAD_LEN
        };
        let count = capacity.min(self.len - self.offset);
        let more = self.offset + count < self.len;
        let header = match (key.dst_addr, key.src_addr) {
            (IpAddress::Ipv4(src), IpAddress::Ipv4(dst)) => {
                let mut ip = Ipv4Packet::new_unchecked(&mut frame[14..34 + count]);
                Ipv4Repr {
                    src_addr: src,
                    dst_addr: dst,
                    next_header: IpProtocol::Udp,
                    payload_len: count,
                    hop_limit: 64,
                }
                .emit(&mut ip, &ChecksumCapabilities::default());
                ip.set_dont_frag(false);
                ip.set_more_frags(more);
                ip.set_frag_offset(self.offset as u16);
                ip.set_ident(self.id as u16);
                ip.fill_checksum();
                34
            }
            (IpAddress::Ipv6(src), IpAddress::Ipv6(dst)) => {
                Ipv6Repr {
                    src_addr: src,
                    dst_addr: dst,
                    next_header: if fragmented {
                        IpProtocol::Ipv6Frag
                    } else {
                        IpProtocol::Udp
                    },
                    payload_len: count + if fragmented { 8 } else { 0 },
                    hop_limit: 64,
                }
                .emit(&mut Ipv6Packet::new_unchecked(&mut frame[14..]));
                if fragmented {
                    frame[54..62].fill(0);
                    frame[54] = 17;
                    frame[56..58]
                        .copy_from_slice(&((self.offset as u16) | u16::from(more)).to_be_bytes());
                    frame[58..62].copy_from_slice(&self.id.to_be_bytes());
                    62
                } else {
                    54
                }
            }
            _ => return None,
        };
        EthernetRepr {
            src_addr: GATEWAY_MAC,
            dst_addr: self.mac,
            ethertype: if matches!(key.src_addr, IpAddress::Ipv4(_)) {
                EthernetProtocol::Ipv4
            } else {
                EthernetProtocol::Ipv6
            },
        }
        .emit(&mut EthernetFrame::new_unchecked(&mut frame[..]));
        frame[header..header + count].copy_from_slice(&self.data[self.offset..self.offset + count]);
        self.offset += count;
        if !more {
            self.key = None;
        }
        Some(header + count)
    }
}
