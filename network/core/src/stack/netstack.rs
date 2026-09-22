//! AnyIP interface that terminates guest traffic addressed to arbitrary IPv4
//! destinations. Acceptance by smoltcp is not policy authorization; the flow
//! layer must admit a connection before opening a host socket.

use smoltcp::iface::{Config, Interface, PollResult, SocketSet};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpCidr, Ipv4Address, Ipv4Cidr, Ipv6Address};

use super::device::{LoadError, QemuDevice};
use super::inspect::{inspect_ingress, FlowKey, IngressInspection};

/// Gateway address on the guest's `10.0.0.0/24` link.
pub const GATEWAY_IP: Ipv4Address = Ipv4Address::new(10, 0, 0, 1);

/// Fixed DHCP lease and host SSH target on the private VM link.
pub const GUEST_IP: Ipv4Address = Ipv4Address::new(10, 0, 0, 2);

pub const GATEWAY_V6: Ipv6Address = Ipv6Address::new(0xfd00, 0x7664, 0, 0, 0, 0, 0, 1);
pub const LINK_LOCAL_V6: Ipv6Address = Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);

pub(super) const LINK_CIDR: Ipv4Cidr = Ipv4Cidr::new(GATEWAY_IP, 24);

/// The gateway MAC we present to the guest. Locally-administered (bit `0x02` of
/// the first octet) and unicast; otherwise arbitrary.
pub const GATEWAY_MAC: EthernetAddress = EthernetAddress([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);

/// Result of inspecting and admitting one decoded inbound frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IngestOutcome {
    Queued,
    DroppedInvalidDestination,
    DroppedInvalidSource,
    Denied(FlowKey),
}

/// smoltcp interface and its single-frame device.
pub struct NetStack {
    iface: Interface,
    device: QemuDevice,
    dhcp: super::dhcp::Server,
    router: super::router::Router,
}

impl NetStack {
    /// Build an AnyIP interface. `now` seeds smoltcp's clock.
    pub fn new(now: Instant) -> Self {
        let mut device = QemuDevice::new();

        let config = Config::new(HardwareAddress::Ethernet(GATEWAY_MAC));
        let mut iface = Interface::new(config, &mut device, now);

        iface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::Ipv4(LINK_CIDR))
                .expect("one IP fits the interface address table");
            addrs
                .push(IpCidr::new(GATEWAY_V6.into(), 64))
                .expect("three link addresses fit");
            addrs
                .push(IpCidr::new(LINK_LOCAL_V6.into(), 64))
                .expect("three link addresses fit");
        });

        iface.set_any_ip(true);

        Self {
            iface,
            device,
            dhcp: super::dhcp::Server::new(),
            router: super::router::Router::new(),
        }
    }

    /// Inspect a decoded frame, request admission for a new SYN, and queue it.
    /// Invalid IPv4 destinations/sources and denied SYNs do not consume the
    /// inbound slot.
    pub fn ingest<F>(
        &mut self,
        now: Instant,
        frame: &[u8],
        admit_new_flow: F,
    ) -> Result<IngestOutcome, LoadError>
    where
        F: FnOnce(&FlowKey) -> bool,
    {
        if self.device.occupied() {
            return Err(LoadError::Occupied);
        }
        let mut reply = [0; super::frame::MAX_FRAME_LEN];
        if let Some(len) = self.dhcp.reply(now, frame, &mut reply) {
            if len != 0 {
                self.device.load_outbound(&reply[..len])?;
            }
            return Ok(IngestOutcome::Queued);
        }
        if self.router.solicit(now, frame) {
            if let Some(len) = self.router.emit(now, &mut reply) {
                self.device.load_outbound(&reply[..len])?;
            }
            return Ok(IngestOutcome::Queued);
        }
        let inspection = inspect_ingress(frame, GATEWAY_MAC);
        match inspection {
            IngressInspection::InvalidDestination => {
                return Ok(IngestOutcome::DroppedInvalidDestination);
            }
            IngressInspection::InvalidSource => {
                return Ok(IngestOutcome::DroppedInvalidSource);
            }
            IngressInspection::Other | IngressInspection::TcpSyn(_) => {}
        }
        self.device.load_inbound(frame)?;

        if let IngressInspection::TcpSyn(flow) = inspection {
            if !admit_new_flow(&flow) {
                self.device.clear_inbound();
                return Ok(IngestOutcome::Denied(flow));
            }
        }

        Ok(IngestOutcome::Queued)
    }

    /// Frame waiting for the QEMU transport, if any.
    pub fn outbound(&self) -> Option<&[u8]> {
        self.device.outbound()
    }

    /// Release an outbound frame after the transport sent it completely.
    pub fn clear_outbound(&mut self) {
        self.device.clear_outbound();
    }

    /// Local datagram services use the same retained frame slot as TCP and NDP.
    pub fn queue_outbound(&mut self, frame: &[u8]) -> Result<(), LoadError> {
        self.device.load_outbound(frame)
    }

    /// Consume a queued inbound frame and produce any response.
    pub fn poll(&mut self, now: Instant, sockets: &mut SocketSet<'_>) -> PollResult {
        let result = self.iface.poll(now, &mut self.device, sockets);
        if !self.device.occupied() {
            let mut frame = [0; super::frame::MAX_FRAME_LEN];
            if let Some(len) = self.router.emit(now, &mut frame) {
                self.device
                    .load_outbound(&frame[..len])
                    .expect("empty bounded output");
            }
        }
        result
    }

    /// Connect a host-accepted flow using the same interface as guest egress.
    pub fn connect_tcp(
        &mut self,
        socket: &mut smoltcp::socket::tcp::Socket<'_>,
        remote: smoltcp::wire::IpEndpoint,
        local: smoltcp::wire::IpEndpoint,
    ) -> Result<(), smoltcp::socket::tcp::ConnectError> {
        socket.connect(self.iface.context(), remote, local)
    }

    /// Next stack timer, to combine with host readiness and flow deadlines.
    pub fn poll_at(&mut self, now: Instant, sockets: &SocketSet<'_>) -> Option<Instant> {
        self.iface
            .poll_at(now, sockets)
            .into_iter()
            .chain(self.router.deadline())
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smoltcp::iface::SocketStorage;
    use smoltcp::phy::ChecksumCapabilities;
    use smoltcp::socket::tcp;
    use smoltcp::wire::{
        ArpOperation, ArpPacket, ArpRepr, EthernetFrame, EthernetProtocol, EthernetRepr, IpAddress,
        IpProtocol, Ipv4Packet, Ipv4Repr, TcpControl, TcpPacket, TcpRepr, TcpSeqNumber,
    };

    fn craft_syn(
        guest_mac: EthernetAddress,
        guest_ip: Ipv4Address,
        server_ip: Ipv4Address,
        src_port: u16,
        dst_port: u16,
    ) -> Vec<u8> {
        let tcp_repr = TcpRepr {
            src_port,
            dst_port,
            control: TcpControl::Syn,
            seq_number: TcpSeqNumber(0x1000),
            ack_number: None,
            window_len: 1024,
            window_scale: None,
            max_seg_size: None,
            sack_permitted: false,
            sack_ranges: [None, None, None],
            timestamp: None,
            payload: &[],
        };
        let ip_repr = Ipv4Repr {
            src_addr: guest_ip,
            dst_addr: server_ip,
            next_header: IpProtocol::Tcp,
            payload_len: tcp_repr.buffer_len(),
            hop_limit: 64,
        };
        let eth_repr = EthernetRepr {
            src_addr: guest_mac,
            dst_addr: GATEWAY_MAC,
            ethertype: EthernetProtocol::Ipv4,
        };

        let mut buf =
            vec![0u8; eth_repr.buffer_len() + ip_repr.buffer_len() + tcp_repr.buffer_len()];
        eth_repr.emit(&mut EthernetFrame::new_unchecked(&mut buf[..]));
        let ip_off = eth_repr.buffer_len();
        {
            let mut packet = Ipv4Packet::new_unchecked(&mut buf[ip_off..]);
            ip_repr.emit(&mut packet, &ChecksumCapabilities::default());
        }
        {
            let tcp_off = ip_off + ip_repr.buffer_len();
            let mut packet = TcpPacket::new_unchecked(&mut buf[tcp_off..]);
            tcp_repr.emit(
                &mut packet,
                &IpAddress::Ipv4(guest_ip),
                &IpAddress::Ipv4(server_ip),
                &ChecksumCapabilities::default(),
            );
        }
        buf
    }

    fn craft_arp_reply(guest_mac: EthernetAddress, guest_ip: Ipv4Address) -> Vec<u8> {
        let arp = ArpRepr::EthernetIpv4 {
            operation: ArpOperation::Reply,
            source_hardware_addr: guest_mac,
            source_protocol_addr: guest_ip,
            target_hardware_addr: GATEWAY_MAC,
            target_protocol_addr: GATEWAY_IP,
        };
        let eth = EthernetRepr {
            src_addr: guest_mac,
            dst_addr: GATEWAY_MAC,
            ethertype: EthernetProtocol::Arp,
        };
        let mut buf = vec![0u8; eth.buffer_len() + arp.buffer_len()];
        eth.emit(&mut EthernetFrame::new_unchecked(&mut buf[..]));
        {
            let mut packet = ArpPacket::new_unchecked(&mut buf[eth.buffer_len()..]);
            arp.emit(&mut packet);
        }
        buf
    }

    #[test]
    fn builds_an_anyip_interface() {
        let stack = NetStack::new(Instant::ZERO);
        assert!(stack.iface.any_ip());
        assert_eq!(stack.iface.ipv4_addr(), Some(GATEWAY_IP));
    }

    #[test]
    fn anyip_terminates_a_flow_to_a_non_owned_destination() {
        let guest_mac = EthernetAddress([0x02, 0x00, 0x00, 0x00, 0x00, 0x02]);
        let guest_ip = Ipv4Address::new(10, 0, 0, 2);
        let server_ip = Ipv4Address::new(93, 184, 216, 34);

        let mut stack = NetStack::new(Instant::ZERO);

        let mut sock_storage = [SocketStorage::EMPTY; 1];
        let mut sockets = SocketSet::new(&mut sock_storage[..]);
        let mut rx = [0u8; 1500];
        let mut tx = [0u8; 1500];
        let socket = tcp::Socket::new(
            tcp::SocketBuffer::new(&mut rx[..]),
            tcp::SocketBuffer::new(&mut tx[..]),
        );
        let handle = sockets.add(socket);
        sockets
            .get_mut::<tcp::Socket>(handle)
            .listen((server_ip, 80))
            .expect("port is non-zero and the socket is fresh");
        assert_eq!(
            sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::Listen
        );

        let syn = craft_syn(guest_mac, guest_ip, server_ip, 49152, 80);
        assert_eq!(
            stack.ingest(Instant::ZERO, &syn, |flow| {
                assert_eq!(
                    *flow,
                    FlowKey {
                        protocol: crate::stack::Protocol::Tcp,
                        src_addr: guest_ip.into(),
                        src_port: 49152,
                        dst_addr: server_ip.into(),
                        dst_port: 80,
                    }
                );
                true
            }),
            Ok(IngestOutcome::Queued)
        );
        stack.poll(Instant::ZERO, &mut sockets);

        assert_eq!(
            sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::SynReceived,
        );
        {
            let out = stack.outbound().expect("an ARP request is queued");
            let eth = EthernetFrame::new_checked(out).unwrap();
            assert_eq!(eth.ethertype(), EthernetProtocol::Arp);
            let arp = ArpPacket::new_checked(eth.payload()).unwrap();
            assert_eq!(arp.operation(), ArpOperation::Request);
        }

        stack.clear_outbound();
        let arp_reply = craft_arp_reply(guest_mac, guest_ip);
        assert_eq!(
            stack.ingest(Instant::ZERO, &arp_reply, |_| panic!(
                "ARP is not a new TCP flow"
            )),
            Ok(IngestOutcome::Queued)
        );
        stack.poll(Instant::from_millis(250), &mut sockets);

        let out = stack.outbound().expect("the SYN/ACK is now queued");
        let eth = EthernetFrame::new_checked(out).unwrap();
        assert_eq!(eth.ethertype(), EthernetProtocol::Ipv4);
        let ipv4 = Ipv4Packet::new_checked(eth.payload()).unwrap();
        assert_eq!(ipv4.src_addr(), server_ip);
        let seg = TcpPacket::new_checked(ipv4.payload()).unwrap();
        assert!(seg.syn() && seg.ack(), "reply is a SYN/ACK");
        assert_eq!(seg.src_port(), 80);
    }

    #[test]
    fn denied_syn_is_dropped_and_releases_inbound_capacity() {
        let guest_mac = EthernetAddress([0x02, 0, 0, 0, 0, 2]);
        let guest_ip = Ipv4Address::new(10, 0, 0, 2);
        let server_ip = Ipv4Address::new(93, 184, 216, 34);
        let key = FlowKey {
            protocol: crate::stack::Protocol::Tcp,
            src_addr: guest_ip.into(),
            src_port: 49152,
            dst_addr: server_ip.into(),
            dst_port: 443,
        };
        let syn = craft_syn(guest_mac, guest_ip, server_ip, key.src_port, key.dst_port);
        let mut stack = NetStack::new(Instant::ZERO);

        assert_eq!(
            stack.ingest(Instant::ZERO, &syn, |flow| {
                assert_eq!(*flow, key);
                false
            }),
            Ok(IngestOutcome::Denied(key))
        );
        assert_eq!(stack.outbound(), None);

        let arp = craft_arp_reply(guest_mac, guest_ip);
        assert_eq!(
            stack.ingest(Instant::ZERO, &arp, |_| panic!("ARP is not a new TCP flow")),
            Ok(IngestOutcome::Queued)
        );
    }

    #[test]
    fn occupied_ingest_does_not_repeat_admission_side_effects() {
        let guest_mac = EthernetAddress([0x02, 0, 0, 0, 0, 2]);
        let guest_ip = Ipv4Address::new(10, 0, 0, 2);
        let server_ip = Ipv4Address::new(93, 184, 216, 34);
        let first = craft_syn(guest_mac, guest_ip, server_ip, 49152, 80);
        let second = craft_syn(guest_mac, guest_ip, server_ip, 49153, 80);
        let mut stack = NetStack::new(Instant::ZERO);

        assert_eq!(
            stack.ingest(Instant::ZERO, &first, |_| true),
            Ok(IngestOutcome::Queued)
        );
        let mut called = false;
        assert_eq!(
            stack.ingest(Instant::ZERO, &second, |_| {
                called = true;
                true
            }),
            Err(LoadError::Occupied)
        );
        assert!(!called);
    }

    #[test]
    fn only_guest_link_hosts_reach_flow_admission() {
        let guest_mac = EthernetAddress([0x02, 0, 0, 0, 0, 2]);
        let server_ip = Ipv4Address::new(93, 184, 216, 34);

        for source in [
            Ipv4Address::new(192, 0, 2, 1),
            Ipv4Address::new(10, 0, 0, 0),
            GATEWAY_IP,
            Ipv4Address::new(10, 0, 0, 255),
        ] {
            let syn = craft_syn(guest_mac, source, server_ip, 49152, 80);
            let mut stack = NetStack::new(Instant::ZERO);
            let mut storage = [SocketStorage::EMPTY; 1];
            let mut sockets = SocketSet::new(&mut storage[..]);
            let mut rx = [0u8; 1500];
            let mut tx = [0u8; 1500];
            let socket = tcp::Socket::new(
                tcp::SocketBuffer::new(&mut rx[..]),
                tcp::SocketBuffer::new(&mut tx[..]),
            );
            let handle = sockets.add(socket);
            sockets
                .get_mut::<tcp::Socket>(handle)
                .listen((server_ip, 80))
                .unwrap();
            let mut called = false;
            assert_eq!(
                stack.ingest(Instant::ZERO, &syn, |_| {
                    called = true;
                    true
                }),
                Ok(IngestOutcome::DroppedInvalidSource)
            );
            assert!(!called, "admission called for source {source}");
            stack.poll(Instant::ZERO, &mut sockets);
            assert_eq!(
                sockets.get::<tcp::Socket>(handle).state(),
                tcp::State::Listen,
                "datapath accepted source {source}"
            );
            assert_eq!(stack.outbound(), None);
        }

        let guest_ip = Ipv4Address::new(10, 0, 0, 2);
        let syn = craft_syn(guest_mac, guest_ip, server_ip, 49152, 80);
        let mut stack = NetStack::new(Instant::ZERO);
        let mut called = false;
        assert_eq!(
            stack.ingest(Instant::ZERO, &syn, |_| {
                called = true;
                true
            }),
            Ok(IngestOutcome::Queued)
        );
        assert!(called);
    }

    #[test]
    fn non_gateway_ipv4_never_reaches_flow_admission() {
        let guest_mac = EthernetAddress([0x02, 0, 0, 0, 0, 2]);
        let off_link = Ipv4Address::new(192, 0, 2, 1);
        let server_ip = Ipv4Address::new(93, 184, 216, 34);

        for destination in [
            EthernetAddress::BROADCAST,
            EthernetAddress([0x01, 0, 0x5e, 0, 0, 1]),
        ] {
            let mut syn = craft_syn(guest_mac, off_link, server_ip, 49152, 80);
            syn[..6].copy_from_slice(&destination.0);
            let mut stack = NetStack::new(Instant::ZERO);
            let mut called = false;
            assert_eq!(
                stack.ingest(Instant::ZERO, &syn, |_| {
                    called = true;
                    true
                }),
                Ok(IngestOutcome::DroppedInvalidDestination)
            );
            assert!(!called, "admission called for L2 destination {destination}");
            assert_eq!(stack.outbound(), None);
        }
    }
}
