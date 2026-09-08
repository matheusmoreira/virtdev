//! Bounded external echo forwarding through unprivileged Linux ping sockets.
use crate::io::{Errno, Poller, UdpSocket};
use core::result::Result;
use linux::definitions::EPOLLIN;
use network::stack::{
    FlowKey, Protocol,
    netstack::{GATEWAY_IP, GATEWAY_MAC, GATEWAY_V6, IngestOutcome, LINK_LOCAL_V6, NetStack},
};
use smoltcp::{
    phy::ChecksumCapabilities,
    time::{Duration, Instant},
    wire::*,
};

struct Flow {
    key: FlowKey,
    mac: EthernetAddress,
    socket: UdpSocket,
    deadline: Instant,
    watched: bool,
    sequences: [Option<u16>; 8],
}

pub struct PingProxy<const FLOWS: usize> {
    flows: [Option<Flow>; FLOWS],
    poller: Poller,
    cursor: usize,
}
impl<const FLOWS: usize> PingProxy<FLOWS> {
    pub fn new() -> Result<Self, Errno> {
        if FLOWS == 0 {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            flows: core::array::from_fn(|_| None),
            poller: Poller::new()?,
            cursor: 0,
        })
    }
    pub fn descriptor(&self) -> i32 {
        self.poller.descriptor()
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.flows
            .iter()
            .filter_map(|f| f.as_ref().map(|f| f.deadline))
            .min()
    }
    pub fn ingest(
        &mut self,
        now: Instant,
        frame: &[u8],
        admit: impl FnOnce(&FlowKey) -> bool,
    ) -> Option<IngestOutcome> {
        let eth = EthernetFrame::new_checked(frame).ok()?;
        let caps = ChecksumCapabilities::default();
        let (src, dst, data, ident, seq) = match eth.ethertype() {
            EthernetProtocol::Ipv4 => {
                let packet = Ipv4Packet::new_checked(eth.payload()).ok()?;
                let ip = Ipv4Repr::parse(&packet, &caps).ok()?;
                if ip.next_header != IpProtocol::Icmp || ip.dst_addr == GATEWAY_IP {
                    return None;
                }
                let icmp = Icmpv4Packet::new_checked(packet.payload()).ok()?;
                let Icmpv4Repr::EchoRequest { ident, seq_no, .. } =
                    Icmpv4Repr::parse(&icmp, &caps).ok()?
                else {
                    return None;
                };
                let b = ip.src_addr.octets();
                if b[..3] != [10, 0, 0]
                    || !(2..=254).contains(&b[3])
                    || ip.dst_addr.is_multicast()
                    || ip.dst_addr.is_broadcast()
                    || ip.dst_addr.is_unspecified()
                {
                    return Some(IngestOutcome::DroppedInvalidSource);
                }
                (
                    ip.src_addr.into(),
                    ip.dst_addr.into(),
                    &eth.payload()
                        [usize::from(packet.header_len())..usize::from(packet.total_len())],
                    ident,
                    seq_no,
                )
            }
            EthernetProtocol::Ipv6 => {
                let packet = Ipv6Packet::new_checked(eth.payload()).ok()?;
                let ip = Ipv6Repr::parse(&packet).ok()?;
                if ip.next_header != IpProtocol::Icmpv6
                    || [GATEWAY_V6, LINK_LOCAL_V6].contains(&ip.dst_addr)
                {
                    return None;
                }
                let icmp = Icmpv6Packet::new_checked(packet.payload()).ok()?;
                let Icmpv6Repr::EchoRequest { ident, seq_no, .. } =
                    Icmpv6Repr::parse(&ip.src_addr, &ip.dst_addr, &icmp, &caps).ok()?
                else {
                    return None;
                };
                if !network::stack::guest_ipv6(ip.src_addr)
                    || ip.dst_addr.is_multicast()
                    || ip.dst_addr.is_unspecified()
                {
                    return Some(IngestOutcome::DroppedInvalidSource);
                }
                (
                    ip.src_addr.into(),
                    ip.dst_addr.into(),
                    &eth.payload()[40..40 + ip.payload_len],
                    ident,
                    seq_no,
                )
            }
            _ => return None,
        };
        if eth.dst_addr() != GATEWAY_MAC || !eth.src_addr().is_unicast() {
            return Some(IngestOutcome::DroppedInvalidDestination);
        }
        let key = FlowKey {
            protocol: Protocol::Icmp,
            src_addr: src,
            dst_addr: dst,
            src_port: ident,
            dst_port: 0,
        };
        for flow in &mut self.flows {
            if flow.as_ref().is_some_and(|f| now >= f.deadline) {
                *flow = None;
            }
        }
        let index = if let Some(index) = self
            .flows
            .iter()
            .position(|f| f.as_ref().is_some_and(|f| f.key == key))
        {
            index
        } else {
            if !admit(&key) {
                return Some(IngestOutcome::Denied(key));
            }
            let Some(index) = self.flows.iter().position(|f| f.is_none()) else {
                return Some(IngestOutcome::Denied(key));
            };
            let socket = match UdpSocket::ping(network::filter::host_destination(dst)) {
                Ok(socket) => socket,
                Err(_) => return Some(IngestOutcome::Denied(key)),
            };
            self.flows[index] = Some(Flow {
                key,
                mac: eth.src_addr(),
                socket,
                deadline: now + Duration::from_secs(10),
                watched: false,
                sequences: [None; 8],
            });
            index
        };
        let flow = self.flows[index].as_mut().unwrap();
        let pending = flow
            .sequences
            .iter()
            .position(|s| *s == Some(seq))
            .or_else(|| flow.sequences.iter().position(Option::is_none));
        let Some(pending) = pending else {
            return Some(IngestOutcome::Denied(key));
        };
        if flow.socket.send(data).is_err() {
            return Some(IngestOutcome::Denied(key));
        }
        flow.sequences[pending] = Some(seq);
        flow.deadline = now + Duration::from_secs(10);
        Some(IngestOutcome::Queued)
    }
    pub fn poll(&mut self, now: Instant, stack: &mut NetStack) -> Result<(), Errno> {
        for flow in &mut self.flows {
            if flow.as_ref().is_some_and(|f| now >= f.deadline) {
                *flow = None;
            }
        }
        if stack.outbound().is_none() {
            let mut payload = [0; 1480];
            for _ in 0..FLOWS {
                let index = self.cursor;
                self.cursor = (self.cursor + 1) % FLOWS;
                let Some(flow) = &mut self.flows[index] else {
                    continue;
                };
                match flow.socket.receive(&mut payload) {
                    Ok(len) if len >= 8 => {
                        let seq = u16::from_be_bytes([payload[6], payload[7]]);
                        let Some(pending) = flow.sequences.iter().position(|s| *s == Some(seq))
                        else {
                            continue;
                        };
                        let ipv4 = matches!(flow.key.src_addr, IpAddress::Ipv4(_));
                        if payload[0] != if ipv4 { 0 } else { 129 }
                            || payload[1] != 0
                            || (!ipv4 && len > 1460)
                        {
                            continue;
                        }
                        flow.sequences[pending] = None;
                        payload[4..6].copy_from_slice(&flow.key.src_port.to_be_bytes());
                        let mut frame = [0; 1514];
                        let header = match (flow.key.dst_addr, flow.key.src_addr) {
                            (IpAddress::Ipv4(src), IpAddress::Ipv4(dst)) => {
                                Icmpv4Packet::new_unchecked(&mut payload[..len]).fill_checksum();
                                Ipv4Repr {
                                    src_addr: src,
                                    dst_addr: dst,
                                    next_header: IpProtocol::Icmp,
                                    payload_len: len,
                                    hop_limit: 64,
                                }
                                .emit(
                                    &mut Ipv4Packet::new_unchecked(&mut frame[14..]),
                                    &ChecksumCapabilities::default(),
                                );
                                34
                            }
                            (IpAddress::Ipv6(src), IpAddress::Ipv6(dst)) => {
                                Icmpv6Packet::new_unchecked(&mut payload[..len])
                                    .fill_checksum(&src, &dst);
                                Ipv6Repr {
                                    src_addr: src,
                                    dst_addr: dst,
                                    next_header: IpProtocol::Icmpv6,
                                    payload_len: len,
                                    hop_limit: 64,
                                }
                                .emit(&mut Ipv6Packet::new_unchecked(&mut frame[14..]));
                                54
                            }
                            _ => return Err(Errno::EIO),
                        };
                        EthernetRepr {
                            src_addr: GATEWAY_MAC,
                            dst_addr: flow.mac,
                            ethertype: if ipv4 {
                                EthernetProtocol::Ipv4
                            } else {
                                EthernetProtocol::Ipv6
                            },
                        }
                        .emit(&mut EthernetFrame::new_unchecked(&mut frame[..]));
                        frame[header..header + len].copy_from_slice(&payload[..len]);
                        stack
                            .queue_outbound(&frame[..header + len])
                            .map_err(|_| Errno::EIO)?;
                        break;
                    }
                    Ok(_) | Err(Errno::EAGAIN | Errno::EINTR) => {}
                    Err(_) => self.flows[index] = None,
                }
            }
        }
        let watch = stack.outbound().is_none();
        for (index, flow) in self.flows.iter_mut().enumerate() {
            let Some(flow) = flow else {
                continue;
            };
            if watch != flow.watched {
                if watch {
                    self.poller
                        .add(flow.socket.descriptor(), index as u64, EPOLLIN)?;
                } else {
                    self.poller.remove(flow.socket.descriptor())?;
                }
                flow.watched = watch;
            }
        }
        Ok(())
    }
}
