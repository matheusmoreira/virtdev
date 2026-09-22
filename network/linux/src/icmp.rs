//! Bounded external echo forwarding through unprivileged Linux ping sockets.
use crate::io::{Errno, Event, Poller, UdpSocket};
use core::result::Result;
use linux::definitions::EPOLLIN;
use network::stack::{
    FlowKey, Protocol,
    address::{guest_ipv4, unicast_destination},
    frame::{IPV4_PAYLOAD_LEN, IPV6_PAYLOAD_LEN, MAX_FRAME_LEN},
    netstack::{GATEWAY_IP, GATEWAY_MAC, GATEWAY_V6, IngestOutcome, LINK_LOCAL_V6, NetStack},
};
use smoltcp::{
    phy::ChecksumCapabilities,
    time::{Duration, Instant},
    wire::*,
};

const ECHO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
struct PendingEcho {
    sequence: u16,
    deadline: Instant,
}

#[derive(Default)]
struct PendingEchoes {
    slots: [Option<PendingEcho>; 8],
}
impl PendingEchoes {
    fn deadline(&self) -> Option<Instant> {
        self.slots.iter().flatten().map(|echo| echo.deadline).min()
    }
    fn expire(&mut self, now: Instant) {
        for slot in &mut self.slots {
            if slot.is_some_and(|echo| now >= echo.deadline) {
                *slot = None;
            }
        }
    }
    fn position(&self, sequence: u16) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| slot.is_some_and(|echo| echo.sequence == sequence))
    }
    fn available(&self, sequence: u16) -> Option<usize> {
        self.position(sequence)
            .or_else(|| self.slots.iter().position(Option::is_none))
    }
    fn sent(&mut self, slot: usize, sequence: u16, now: Instant) {
        // A retry refreshes only its own sequence, never another lost request.
        self.slots[slot] = Some(PendingEcho {
            sequence,
            deadline: now + ECHO_TIMEOUT,
        });
    }
    fn received(&mut self, sequence: u16) -> bool {
        let Some(slot) = self.position(sequence) else {
            return false;
        };
        self.slots[slot] = None;
        true
    }
}

struct Flow {
    key: FlowKey,
    mac: EthernetAddress,
    socket: UdpSocket,
    idle_deadline: Instant,
    watched: bool,
    readable: bool,
    sequences: PendingEchoes,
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
            .filter_map(|f| {
                f.as_ref().map(|f| {
                    f.sequences
                        .deadline()
                        .map_or(f.idle_deadline, |d| d.min(f.idle_deadline))
                })
            })
            .min()
    }
    fn expire(&mut self, now: Instant) {
        for flow in &mut self.flows {
            if flow.as_ref().is_some_and(|f| now >= f.idle_deadline) {
                *flow = None;
            } else if let Some(flow) = flow {
                flow.sequences.expire(now);
            }
        }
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
                if ip.next_header != IpProtocol::Icmp {
                    return None;
                }
                if packet.header_len() != 20 {
                    return Some(IngestOutcome::DroppedInvalidDestination);
                }
                if ip.dst_addr == GATEWAY_IP {
                    return None;
                }
                let icmp = Icmpv4Packet::new_checked(packet.payload()).ok()?;
                let Icmpv4Repr::EchoRequest { ident, seq_no, .. } =
                    Icmpv4Repr::parse(&icmp, &caps).ok()?
                else {
                    return None;
                };
                if !guest_ipv4(ip.src_addr) {
                    return Some(IngestOutcome::DroppedInvalidSource);
                }
                if !unicast_destination(ip.dst_addr.into()) {
                    return Some(IngestOutcome::DroppedInvalidDestination);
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
                if !network::stack::guest_ipv6(ip.src_addr) {
                    return Some(IngestOutcome::DroppedInvalidSource);
                }
                if !unicast_destination(ip.dst_addr.into()) {
                    return Some(IngestOutcome::DroppedInvalidDestination);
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
        if !eth.src_addr().is_unicast() {
            return Some(IngestOutcome::DroppedInvalidSource);
        }
        if eth.dst_addr() != GATEWAY_MAC {
            return Some(IngestOutcome::DroppedInvalidDestination);
        }
        let key = FlowKey {
            protocol: Protocol::Icmp,
            src_addr: src,
            dst_addr: dst,
            src_port: ident,
            dst_port: 0,
        };
        // A mapped IPv6 guest destination uses an IPv4 host ping socket. ICMP
        // types/checksums belong to that host family, while the flow retains
        // the original guest addresses for the reply.
        let mut translated = [0; IPV6_PAYLOAD_LEN];
        let request = if matches!(dst, IpAddress::Ipv6(ip) if ip.to_ipv4_mapped().is_some()) {
            let Some(request) = translated.get_mut(..data.len()) else {
                return Some(IngestOutcome::DroppedInvalidDestination);
            };
            request.copy_from_slice(data);
            request[0] = 8;
            Icmpv4Packet::new_unchecked(&mut *request).fill_checksum();
            &*request
        } else {
            data
        };
        self.expire(now);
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
                idle_deadline: now + ECHO_TIMEOUT,
                watched: false,
                readable: false,
                sequences: PendingEchoes::default(),
            });
            index
        };
        let flow = self.flows[index].as_mut().unwrap();
        let pending = flow.sequences.available(seq);
        let Some(pending) = pending else {
            return Some(IngestOutcome::Denied(key));
        };
        if flow.socket.send(request).is_err() {
            return Some(IngestOutcome::Denied(key));
        }
        flow.sequences.sent(pending, seq, now);
        flow.idle_deadline = now + ECHO_TIMEOUT;
        Some(IngestOutcome::Queued)
    }
    pub fn poll(&mut self, now: Instant, stack: &mut NetStack) -> Result<(), Errno> {
        self.expire(now);
        if self.flows.iter().flatten().any(|flow| flow.watched) {
            let mut events = [const { Event { events: 0, data: 0 } }; FLOWS];
            let count = match self.poller.wait(&mut events, 0) {
                Ok(count) => count,
                Err(Errno::EINTR) => 0,
                Err(error) => return Err(error),
            };
            for event in &events[..count] {
                if let Some(Some(flow)) = self.flows.get_mut(event.data as usize) {
                    // Errors and hangups also require a receive attempt.
                    flow.readable = true;
                }
            }
        }
        if stack.outbound().is_none() {
            let mut payload = [0; IPV4_PAYLOAD_LEN];
            for _ in 0..FLOWS {
                let index = self.cursor;
                self.cursor = (self.cursor + 1) % FLOWS;
                let Some(flow) = &mut self.flows[index] else {
                    continue;
                };
                if !flow.readable {
                    continue;
                }
                match flow.socket.receive(&mut payload) {
                    Ok(len) if len >= 8 => {
                        let seq = u16::from_be_bytes([payload[6], payload[7]]);
                        let ipv4 = matches!(flow.key.src_addr, IpAddress::Ipv4(_));
                        let host_ipv4 = matches!(
                            network::filter::host_destination(flow.key.dst_addr),
                            IpAddress::Ipv4(_)
                        );
                        if payload[0] != if host_ipv4 { 0 } else { 129 }
                            || payload[1] != 0
                            || (!ipv4 && len > IPV6_PAYLOAD_LEN)
                        {
                            continue;
                        }
                        if !flow.sequences.received(seq) {
                            continue;
                        }
                        payload[0] = if ipv4 { 0 } else { 129 };
                        payload[4..6].copy_from_slice(&flow.key.src_port.to_be_bytes());
                        let mut frame = [0; MAX_FRAME_LEN];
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
                    Err(Errno::EAGAIN) => flow.readable = false,
                    Ok(_) | Err(Errno::EINTR) => {}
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

#[cfg(test)]
mod tests {
    use super::*;
    use network::stack::datagram;

    #[test]
    fn lost_echo_sequences_expire_during_continuing_successful_traffic() {
        let mut pending = PendingEchoes::default();
        for sequence in 0..100 {
            let now = Instant::from_secs(i64::from(sequence));
            pending.expire(now);
            // Lose one reply every nine seconds, with successful probes between.
            // A shared ten-second deadline would accumulate eight lost replies.
            let slot = pending
                .available(sequence)
                .expect("old losses release their slots");
            pending.sent(slot, sequence, now);
            if sequence % 9 != 0 {
                assert!(pending.received(sequence));
            }
            if sequence >= 10 {
                assert!(
                    !pending.received(sequence - 10),
                    "expired reply must be ignored"
                );
            }
            assert!(pending.slots.iter().flatten().count() <= 2);
            assert!(pending.deadline().is_some_and(|deadline| deadline > now));
        }
        pending.expire(Instant::from_secs(109));
        assert!(pending.deadline().is_none());
    }

    #[test]
    fn full_echo_window_reclaims_only_expired_sequences_and_retries_refresh_one() {
        let mut pending = PendingEchoes::default();
        for sequence in 0..8 {
            let slot = pending.available(sequence).unwrap();
            pending.sent(slot, sequence, Instant::from_secs(i64::from(sequence)));
        }
        assert_eq!(pending.available(8), None);
        // Refresh sequence zero without extending the other seven lifetimes.
        let slot = pending.available(0).unwrap();
        pending.sent(slot, 0, Instant::from_secs(9));
        assert_eq!(pending.deadline(), Some(Instant::from_secs(11)));
        pending.expire(Instant::from_secs(11));
        assert!(!pending.received(1));
        assert!(pending.position(0).is_some());
        assert!(pending.position(2).is_some());
        let slot = pending.available(8).unwrap();
        pending.sent(slot, 8, Instant::from_secs(11));
        assert!(pending.received(8));
        assert!(!pending.received(8), "duplicate reply consumes no slot");
        pending.expire(Instant::from_secs(19));
        assert!(pending.deadline().is_none());
    }

    #[test]
    fn echo_expiry_and_cached_readiness_survive_occupied_output() {
        let mut proxy = PingProxy::<1>::new().unwrap();
        let mut stack = NetStack::new(Instant::ZERO);
        let mut sequences = PendingEchoes::default();
        sequences.sent(0, 1, Instant::ZERO);
        sequences.sent(1, 2, Instant::from_secs(5));
        proxy.flows[0] = Some(Flow {
            key: FlowKey {
                protocol: Protocol::Icmp,
                src_addr: "10.0.0.2".parse().unwrap(),
                src_port: 1234,
                dst_addr: "192.0.2.1".parse().unwrap(),
                dst_port: 0,
            },
            mac: EthernetAddress([2, 0, 0, 0, 0, 2]),
            // An empty datagram socket models a receive that ends at EAGAIN.
            // No request or reply is sent by this fixture.
            socket: UdpSocket::connect(Ipv4Address::LOCALHOST.into(), 9).unwrap(),
            idle_deadline: Instant::from_secs(15),
            watched: false,
            readable: false,
            sequences,
        });
        proxy.poll(Instant::from_secs(5), &mut stack).unwrap();
        assert!(proxy.flows[0].as_ref().unwrap().watched);
        proxy.flows[0].as_mut().unwrap().readable = true;
        assert_eq!(proxy.deadline(), Some(Instant::from_secs(10)));
        stack.queue_outbound(&[0; 14]).unwrap();
        proxy.poll(Instant::from_secs(10), &mut stack).unwrap();
        let flow = proxy.flows[0].as_ref().unwrap();
        assert!(!flow.watched && flow.readable);
        assert!(flow.sequences.position(1).is_none());
        assert!(flow.sequences.position(2).is_some());
        assert_eq!(proxy.deadline(), Some(Instant::from_secs(15)));
        stack.clear_outbound();
        proxy.poll(Instant::from_secs(10), &mut stack).unwrap();
        let flow = proxy.flows[0].as_ref().unwrap();
        assert!(flow.watched && !flow.readable);
        proxy.poll(Instant::from_secs(15), &mut stack).unwrap();
        assert!(proxy.flows[0].is_none());
        assert!(proxy.deadline().is_none());
    }

    fn packet(protocol: Protocol, src: IpAddress, dst: IpAddress) -> Vec<u8> {
        let caps = ChecksumCapabilities::default();
        let ipv4 = matches!(src, IpAddress::Ipv4(_));
        let header = if ipv4 { 34 } else { 54 };
        let mut frame = vec![0; header + if protocol == Protocol::Tcp { 20 } else { 8 }];
        let next_header = match protocol {
            Protocol::Tcp => {
                TcpRepr {
                    src_port: 40000,
                    dst_port: 8080,
                    control: TcpControl::Syn,
                    seq_number: TcpSeqNumber(1),
                    ack_number: None,
                    window_len: 1024,
                    window_scale: None,
                    max_seg_size: None,
                    sack_permitted: false,
                    sack_ranges: [None; 3],
                    timestamp: None,
                    payload: &[],
                }
                .emit(
                    &mut TcpPacket::new_unchecked(&mut frame[header..]),
                    &src,
                    &dst,
                    &caps,
                );
                IpProtocol::Tcp
            }
            Protocol::Udp => {
                UdpRepr {
                    src_port: 40000,
                    dst_port: 8080,
                }
                .emit(
                    &mut UdpPacket::new_unchecked(&mut frame[header..]),
                    &src,
                    &dst,
                    0,
                    |_| {},
                    &caps,
                );
                IpProtocol::Udp
            }
            Protocol::Icmp => match (src, dst) {
                (IpAddress::Ipv4(_), IpAddress::Ipv4(_)) => {
                    Icmpv4Repr::EchoRequest {
                        ident: 1234,
                        seq_no: 1,
                        data: &[],
                    }
                    .emit(
                        &mut Icmpv4Packet::new_unchecked(&mut frame[header..]),
                        &caps,
                    );
                    IpProtocol::Icmp
                }
                (IpAddress::Ipv6(src), IpAddress::Ipv6(dst)) => {
                    Icmpv6Repr::EchoRequest {
                        ident: 1234,
                        seq_no: 1,
                        data: &[],
                    }
                    .emit(
                        &src,
                        &dst,
                        &mut Icmpv6Packet::new_unchecked(&mut frame[header..]),
                        &caps,
                    );
                    IpProtocol::Icmpv6
                }
                _ => unreachable!(),
            },
        };
        let payload_len = frame.len() - header;
        match (src, dst) {
            (IpAddress::Ipv4(src_addr), IpAddress::Ipv4(dst_addr)) => {
                Ipv4Repr {
                    src_addr,
                    dst_addr,
                    next_header,
                    payload_len,
                    hop_limit: 64,
                }
                .emit(&mut Ipv4Packet::new_unchecked(&mut frame[14..]), &caps);
            }
            (IpAddress::Ipv6(src_addr), IpAddress::Ipv6(dst_addr)) => {
                Ipv6Repr {
                    src_addr,
                    dst_addr,
                    next_header,
                    payload_len,
                    hop_limit: 64,
                }
                .emit(&mut Ipv6Packet::new_unchecked(&mut frame[14..]));
            }
            _ => unreachable!(),
        }
        EthernetRepr {
            src_addr: EthernetAddress([2, 0, 0, 0, 0, 2]),
            dst_addr: GATEWAY_MAC,
            ethertype: if ipv4 {
                EthernetProtocol::Ipv4
            } else {
                EthernetProtocol::Ipv6
            },
        }
        .emit(&mut EthernetFrame::new_unchecked(&mut frame[..]));
        frame
    }

    fn reaches_admission(protocol: Protocol, frame: &[u8]) -> bool {
        match protocol {
            Protocol::Tcp => {
                let mut stack = NetStack::new(Instant::ZERO);
                let mut admitted = false;
                stack
                    .ingest(Instant::ZERO, frame, |_| {
                        admitted = true;
                        false
                    })
                    .unwrap();
                admitted
            }
            Protocol::Udp => datagram::parse(frame)
                .ok()
                .flatten()
                .is_some_and(|part| datagram::udp_key(part.identity, part.data).is_ok()),
            Protocol::Icmp => {
                // Admission always denies: packet tests never open a ping socket.
                let mut proxy = PingProxy::<1>::new().unwrap();
                let mut admitted = false;
                proxy.ingest(Instant::ZERO, frame, |_| {
                    admitted = true;
                    false
                });
                admitted
            }
        }
    }

    #[test]
    fn transport_parsers_share_ipv4_source_and_canonical_destination_rules() {
        for protocol in [Protocol::Tcp, Protocol::Udp, Protocol::Icmp] {
            for (source, allowed) in [
                ("10.0.0.2", true),
                ("10.0.0.254", true),
                ("10.0.0.0", false),
                ("10.0.0.1", false),
                ("10.0.0.255", false),
                ("192.0.2.1", false),
            ] {
                let frame = packet(
                    protocol,
                    source.parse().unwrap(),
                    "192.0.2.2".parse().unwrap(),
                );
                assert_eq!(
                    reaches_admission(protocol, &frame),
                    allowed,
                    "{protocol:?} {source}"
                );
            }
            for (destination, allowed) in [
                ("192.0.2.2", true),
                ("0.0.0.0", false),
                ("224.0.0.5", false),
                ("255.255.255.255", false),
                ("10.0.0.255", false),
                ("2001:db8::2", true),
                ("::ffff:192.0.2.2", true),
                ("::", false),
                ("ff02::1", false),
                ("::ffff:0.0.0.0", false),
                ("::ffff:224.0.0.5", false),
                ("::ffff:255.255.255.255", false),
                ("::ffff:10.0.0.255", false),
            ] {
                let dst: IpAddress = destination.parse().unwrap();
                let src = if matches!(dst, IpAddress::Ipv4(_)) {
                    "10.0.0.2"
                } else {
                    "fd00:7664::2"
                };
                let frame = packet(protocol, src.parse().unwrap(), dst);
                assert_eq!(
                    reaches_admission(protocol, &frame),
                    allowed,
                    "{protocol:?} {destination}"
                );
            }
        }
    }

    #[test]
    fn every_transport_rejects_checksummed_ipv4_nop_options() {
        for protocol in [Protocol::Tcp, Protocol::Udp, Protocol::Icmp] {
            let mut frame = packet(
                protocol,
                "10.0.0.2".parse().unwrap(),
                "192.0.2.2".parse().unwrap(),
            );
            assert!(reaches_admission(protocol, &frame));
            frame.splice(34..34, [1; 4]);
            let mut ip = Ipv4Packet::new_unchecked(&mut frame[14..]);
            ip.set_header_len(24);
            ip.set_total_len(ip.total_len() + 4);
            ip.fill_checksum();
            assert!(ip.verify_checksum());
            assert!(!reaches_admission(protocol, &frame), "{protocol:?}");
        }
    }
}
