use network::stack::FlowKey;
use network::stack::netstack::IngestOutcome;
use network_linux::io::{Event, Poller};
use network_linux::tcp::{TcpBuffers, TcpProxy, Timeouts};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet, SocketStorage};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, EthernetRepr, HardwareAddress, IpAddress,
    IpCidr, IpProtocol, Ipv4Address, Ipv4Packet, Ipv4Repr, Ipv6Address, TcpControl, TcpPacket,
    TcpRepr, TcpSeqNumber,
};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::time::{Duration, Instant as Clock};

#[cfg(feature = "runtime")]
#[path = "support/runtime.rs"]
mod runtime;

const GUEST_IP: Ipv4Address = Ipv4Address::new(10, 0, 0, 2);
const GUEST_MAC: EthernetAddress = EthernetAddress([2, 0, 0, 0, 0, 2]);
const GW_MAC: EthernetAddress = EthernetAddress([2, 0, 0, 0, 0, 1]);

#[derive(Default)]
struct GuestDevice {
    incoming: VecDeque<Vec<u8>>,
    outgoing: VecDeque<Vec<u8>>,
}

struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        self.0.push_back(frame);
        result
    }
}

impl Device for GuestDevice {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> {
        Some((Rx(self.incoming.pop_front()?), Tx(&mut self.outgoing)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.outgoing))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps.max_burst_size = Some(1);
        caps
    }
}

struct Guest<'a, const N: usize> {
    iface: Interface,
    device: GuestDevice,
    sockets: SocketSet<'a>,
    handles: [SocketHandle; N],
}

impl<'a, const N: usize> Guest<'a, N> {
    fn new(
        storage: &'a mut [SocketStorage<'a>; N],
        buffers: &'a mut [([u8; 1024], [u8; 1024]); N],
    ) -> Self {
        let mut device = GuestDevice::default();
        let mut iface = Interface::new(
            Config::new(HardwareAddress::Ethernet(GUEST_MAC)),
            &mut device,
            Instant::ZERO,
        );
        iface.update_ip_addrs(|ips| {
            ips.push(IpCidr::new(GUEST_IP.into(), 24)).unwrap();
            ips.push(IpCidr::new(
                Ipv6Address::new(0xfd00, 0x7664, 0, 0, 0, 0, 0, 2).into(),
                64,
            ))
            .unwrap();
            ips.push(IpCidr::new(
                Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0, 2).into(),
                64,
            ))
            .unwrap();
        });
        iface
            .routes_mut()
            .add_default_ipv6_route(network::stack::netstack::LINK_LOCAL_V6)
            .unwrap();
        iface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Address::new(10, 0, 0, 1))
            .unwrap();
        let mut sockets = SocketSet::new(&mut storage[..]);
        let mut buffers = buffers.iter_mut();
        let handles = core::array::from_fn(|_| {
            let (rx, tx) = buffers.next().unwrap();
            sockets.add(tcp::Socket::new(
                tcp::SocketBuffer::new(&mut rx[..]),
                tcp::SocketBuffer::new(&mut tx[..]),
            ))
        });
        Self {
            iface,
            device,
            sockets,
            handles,
        }
    }

    fn connect(&mut self, index: usize, port: u16, source_port: u16) {
        self.sockets
            .get_mut::<tcp::Socket>(self.handles[index])
            .connect(
                self.iface.context(),
                (Ipv4Address::LOCALHOST, port),
                source_port,
            )
            .unwrap();
    }

    fn socket(&mut self, index: usize) -> &mut tcp::Socket<'a> {
        self.sockets.get_mut(self.handles[index])
    }

    fn step<const FLOWS: usize>(
        &mut self,
        proxy: &mut TcpProxy<'_, FLOWS>,
        now: Instant,
        admit: &mut impl FnMut(&FlowKey) -> bool,
    ) {
        self.iface.poll(now, &mut self.device, &mut self.sockets);
        if let Some(frame) = self.device.outgoing.front() {
            match proxy.ingest(now, frame, admit) {
                Ok(_) => {
                    self.device.outgoing.pop_front();
                }
                Err(network::stack::LoadError::Occupied) => {}
                Err(error) => panic!("guest frame rejected: {error:?}"),
            }
        }
        proxy.poll(now).unwrap();
        if let Some(frame) = proxy.outbound() {
            self.device.incoming.push_back(frame.to_vec());
            proxy.clear_outbound();
        }
    }
}

fn listener() -> TcpListener {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn accept(listener: &TcpListener) -> Option<TcpStream> {
    match listener.accept() {
        Ok((peer, _)) => {
            peer.set_nonblocking(true).unwrap();
            Some(peer)
        }
        Err(error) if error.kind() == ErrorKind::WouldBlock => None,
        Err(error) => panic!("accept: {error}"),
    }
}

fn until(mut f: impl FnMut(Instant) -> bool) {
    let clock = Clock::now();
    loop {
        assert!(
            clock.elapsed() < Duration::from_secs(5),
            "TCP forwarding timed out"
        );
        if f(Instant::from_millis(clock.elapsed().as_millis() as i64)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn syn(key: FlowKey) -> Vec<u8> {
    let (IpAddress::Ipv4(src), IpAddress::Ipv4(dst)) = (key.src_addr, key.dst_addr) else {
        panic!("expected IPv4 test flow")
    };
    let seg = TcpRepr {
        src_port: key.src_port,
        dst_port: key.dst_port,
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
    let ip = Ipv4Repr {
        src_addr: src,
        dst_addr: dst,
        next_header: IpProtocol::Tcp,
        payload_len: seg.buffer_len(),
        hop_limit: 64,
    };
    let eth = EthernetRepr {
        src_addr: GUEST_MAC,
        dst_addr: GW_MAC,
        ethertype: EthernetProtocol::Ipv4,
    };
    let mut frame = vec![0; eth.buffer_len() + ip.buffer_len() + seg.buffer_len()];
    eth.emit(&mut EthernetFrame::new_unchecked(&mut frame[..]));
    ip.emit(
        &mut Ipv4Packet::new_unchecked(&mut frame[14..]),
        &ChecksumCapabilities::default(),
    );
    seg.emit(
        &mut TcpPacket::new_unchecked(&mut frame[34..]),
        &key.src_addr,
        &key.dst_addr,
        &ChecksumCapabilities::default(),
    );
    frame
}

#[cfg(feature = "runtime")]
#[test]
fn freestanding_executable_forwards_tcp_over_split_unix_stream() {
    let listener = listener();
    let port = listener.local_addr().unwrap().port();
    // Never read the monitor while forwarding: it fills up, yet the full TCP
    // exchange must complete with the same data and close semantics.
    let (mut backend, monitor) =
        runtime::Backend::monitored(&[format!("--allow-tcp=127.0.0.1:{port}")]);
    let mut link = runtime::Link::new(backend.connect());
    let mut storage = [SocketStorage::EMPTY; 1];
    let mut buffers = [([0; 1024], [0; 1024])];
    let mut guest = Guest::new(&mut storage, &mut buffers);
    guest.connect(0, port, 49152);
    let request: Vec<u8> = (0..8192).map(|n| (n % 251) as u8).collect();
    let response: Vec<u8> = request.iter().map(|b| b ^ 0xa5).collect();
    let mut peer = None;
    let mut sent = 0;
    let mut host_received = Vec::new();
    let mut guest_received = Vec::new();
    let mut replied = 0;
    let mut guest_closed = false;
    let mut host_closed = false;
    let mut host_eof = false;
    until(|now| {
        guest.iface.poll(now, &mut guest.device, &mut guest.sockets);
        link.step(&mut guest.device.outgoing, &mut guest.device.incoming);
        if peer.is_none() {
            peer = accept(&listener);
        }
        let socket = guest.socket(0);
        if socket.can_send() && sent < request.len() {
            sent += socket.send_slice(&request[sent..]).unwrap();
        }
        if sent == request.len() && !guest_closed {
            socket.close();
            guest_closed = true;
        }
        if socket.can_recv() {
            let mut bytes = [0; 1024];
            let n = socket.recv_slice(&mut bytes).unwrap();
            guest_received.extend_from_slice(&bytes[..n]);
        }
        if let Some(peer) = &mut peer {
            if !host_eof {
                let mut bytes = [0; 1024];
                match peer.read(&mut bytes) {
                    Ok(0) => {
                        host_eof = true;
                        assert_eq!(host_received, request);
                    }
                    Ok(n) => host_received.extend_from_slice(&bytes[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) => panic!("host read: {e}"),
                }
            } else if replied < response.len() {
                match peer.write(&response[replied..]) {
                    Ok(n) => replied += n,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) => panic!("host write: {e}"),
                }
            } else if !host_closed {
                peer.shutdown(Shutdown::Write).unwrap();
                host_closed = true;
            }
        }
        guest_closed && host_closed && !socket.may_recv()
    });
    assert_eq!(guest_received, response);
    let mut record = [0; network_linux::monitor::MAX_RECORD_LEN];
    assert!(monitor.recv(&mut record).unwrap() >= 32);
    assert_eq!(&record[..4], b"VDN1");
    drop(link);
    assert!(backend.wait().success());
}

#[cfg(feature = "runtime")]
#[test]
fn executable_denies_without_a_grant_and_stops_on_truncated_eof() {
    let listener = listener();
    let mut backend = runtime::Backend::start(&[]);
    let mut stream = backend.connect();
    let packet = syn(FlowKey {
        protocol: network::stack::Protocol::Tcp,
        src_addr: GUEST_IP.into(),
        src_port: 49152,
        dst_addr: Ipv4Address::LOCALHOST.into(),
        dst_port: listener.local_addr().unwrap().port(),
    });
    let mut wire = (packet.len() as u32).to_be_bytes().to_vec();
    wire.extend_from_slice(&packet);
    stream.write_all(&wire).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert!(accept(&listener).is_none());
    assert!(backend.child.try_wait().unwrap().is_none());
    stream.write_all(&[0, 0]).unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    assert_eq!(backend.wait().code(), Some(1));
    assert!(accept(&listener).is_none());
}

#[test]
fn forwards_more_than_buffer_capacity_and_preserves_half_closes() {
    let listener = listener();
    let port = listener.local_addr().unwrap().port();
    let mut proxy_storage = [SocketStorage::EMPTY; 1];
    let mut proxy_buffers = [TcpBuffers::<64>::new(); 1];
    let mut proxy = TcpProxy::new(
        Instant::ZERO,
        &mut proxy_storage,
        &mut proxy_buffers,
        Timeouts::default(),
    )
    .unwrap();
    let mut guest_storage = [SocketStorage::EMPTY; 1];
    let mut guest_buffers = [([0; 1024], [0; 1024]); 1];
    let mut guest = Guest::new(&mut guest_storage, &mut guest_buffers);
    guest.connect(0, port, 49152);

    let request: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
    let response: Vec<u8> = request.iter().map(|b| b ^ 0x5a).collect();
    let mut peer = None;
    let mut sent = 0;
    let mut guest_closed = false;
    let mut host_received = Vec::new();
    let mut host_eof = false;
    let mut replied = 0;
    let mut host_closed = false;
    let mut guest_received = Vec::new();

    until(|now| {
        guest.step(&mut proxy, now, &mut |_| true);
        if peer.is_none() {
            peer = accept(&listener);
        }
        let socket = guest.socket(0);
        if socket.can_send() && sent < request.len() {
            sent += socket.send_slice(&request[sent..]).unwrap();
        }
        if sent == request.len() && !guest_closed {
            socket.close();
            guest_closed = true;
        }
        if socket.can_recv() {
            let mut bytes = [0; 37];
            let n = socket.recv_slice(&mut bytes).unwrap();
            guest_received.extend_from_slice(&bytes[..n]);
        }
        if let Some(peer) = &mut peer {
            if !host_eof {
                let mut bytes = [0; 29];
                match peer.read(&mut bytes) {
                    Ok(0) => {
                        host_eof = true;
                        assert_eq!(host_received, request);
                    }
                    Ok(n) => host_received.extend_from_slice(&bytes[..n]),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(error) => panic!("host read: {error}"),
                }
            } else if replied < response.len() {
                match peer.write(&response[replied..]) {
                    Ok(n) => replied += n,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(error) => panic!("host write: {error}"),
                }
            } else if !host_closed {
                peer.shutdown(Shutdown::Write).unwrap();
                host_closed = true;
            }
        }
        guest_closed && host_closed && !socket.may_recv() && proxy.is_empty()
    });
    assert_eq!(guest_received, response);
    assert!(accept(&listener).is_none());
}

#[test]
fn same_destination_flows_forward_to_independent_host_connections() {
    let listener = listener();
    let port = listener.local_addr().unwrap().port();
    let mut proxy_storage = [const { SocketStorage::EMPTY }; 2];
    let mut proxy_buffers = [const { TcpBuffers::<64>::new() }; 2];
    let mut proxy = TcpProxy::new(
        Instant::ZERO,
        &mut proxy_storage,
        &mut proxy_buffers,
        Timeouts::default(),
    )
    .unwrap();
    let mut guest_storage = [const { SocketStorage::EMPTY }; 2];
    let mut guest_buffers = [([0; 1024], [0; 1024]); 2];
    let mut guest = Guest::new(&mut guest_storage, &mut guest_buffers);
    guest.connect(0, port, 49152);
    guest.connect(1, port, 49153);
    let messages: [&[u8]; 2] = [b"first connection", b"second connection"];
    let mut sent = [false; 2];
    let mut received = [Vec::new(), Vec::new()];
    let mut peers: Vec<TcpStream> = Vec::new();
    let mut admissions = Vec::new();
    until(|now| {
        guest.step(&mut proxy, now, &mut |key| {
            admissions.push(*key);
            true
        });
        if let Some(peer) = accept(&listener) {
            peers.push(peer);
        }
        for index in 0..2 {
            let socket = guest.socket(index);
            if socket.can_send() && !sent[index] {
                assert_eq!(
                    socket.send_slice(messages[index]).unwrap(),
                    messages[index].len()
                );
                sent[index] = true;
            }
            if socket.can_recv() {
                let mut bytes = [0; 64];
                let n = socket.recv_slice(&mut bytes).unwrap();
                received[index].extend_from_slice(&bytes[..n]);
            }
        }
        for peer in &mut peers {
            let mut bytes = [0; 64];
            match peer.read(&mut bytes) {
                Ok(n) => peer.write_all(&bytes[..n]).unwrap(),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => panic!("echo: {error}"),
            }
        }
        received
            .iter()
            .zip(messages)
            .all(|(bytes, expected)| bytes == expected)
    });
    assert_eq!(peers.len(), 2);
    assert_eq!(admissions.len(), 2);
    assert_ne!(admissions[0].src_port, admissions[1].src_port);
    assert_eq!(proxy.len(), 2);

    // An outer reactor can sleep through idle writable connections and wake
    // when host data arrives, instead of repeatedly polling the entire pool.
    let outer = Poller::new().unwrap();
    outer
        .add(proxy.readiness_descriptor(), 1, linux::definitions::EPOLLIN)
        .unwrap();
    let mut events = [Event { events: 0, data: 0 }];
    assert_eq!(outer.wait(&mut events, 0), Ok(0));
    peers[0].write_all(b"wake").unwrap();
    assert_eq!(outer.wait(&mut events, 1000), Ok(1));
    let mut wake = Vec::new();
    until(|now| {
        guest.step(&mut proxy, now, &mut |_| panic!("existing admission"));
        for index in 0..2 {
            if guest.socket(index).can_recv() {
                let mut bytes = [0; 4];
                let n = guest.socket(index).recv_slice(&mut bytes).unwrap();
                wake.extend_from_slice(&bytes[..n]);
            }
        }
        wake.len() == 4
    });
    assert_eq!(wake, b"wake");
    // New guest data on an idle host socket must progress even without a
    // preceding EPOLLOUT event; the idle interest set only watched reads.
    assert_eq!(guest.socket(1).send_slice(b"next"), Ok(4));
    let mut next = Vec::new();
    until(|now| {
        guest.step(&mut proxy, now, &mut |_| panic!("existing admission"));
        for peer in &mut peers {
            let mut bytes = [0; 4];
            match peer.read(&mut bytes) {
                Ok(n) => next.extend_from_slice(&bytes[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                result => panic!("unexpected host read: {result:?}"),
            }
        }
        next.len() == 4
    });
    assert_eq!(next, b"next");
}

#[test]
fn host_fin_keeps_the_guest_to_host_direction_open() {
    let listener = listener();
    let port = listener.local_addr().unwrap().port();
    let mut proxy_storage = [SocketStorage::EMPTY; 1];
    let mut proxy_buffers = [TcpBuffers::<64>::new(); 1];
    let mut proxy = TcpProxy::new(
        Instant::ZERO,
        &mut proxy_storage,
        &mut proxy_buffers,
        Timeouts::default(),
    )
    .unwrap();
    let mut guest_storage = [SocketStorage::EMPTY; 1];
    let mut guest_buffers = [([0; 1024], [0; 1024]); 1];
    let mut guest = Guest::new(&mut guest_storage, &mut guest_buffers);
    guest.connect(0, port, 49152);
    let mut peer = None;
    let mut received = Vec::new();
    let mut sent_after_eof = false;
    let mut host_received = Vec::new();
    let mut host_eof = false;
    until(|now| {
        guest.step(&mut proxy, now, &mut |_| true);
        if peer.is_none() {
            peer = accept(&listener);
            if let Some(peer) = &mut peer {
                peer.write_all(b"ready").unwrap();
                peer.shutdown(Shutdown::Write).unwrap();
            }
        }
        let socket = guest.socket(0);
        if socket.can_recv() {
            let mut bytes = [0; 64];
            let n = socket.recv_slice(&mut bytes).unwrap();
            received.extend_from_slice(&bytes[..n]);
        }
        if received == b"ready" && !socket.may_recv() && !sent_after_eof {
            assert!(socket.can_send());
            assert_eq!(socket.send_slice(b"after FIN").unwrap(), 9);
            socket.close();
            sent_after_eof = true;
        }
        if let Some(peer) = &mut peer {
            let mut bytes = [0; 64];
            match peer.read(&mut bytes) {
                Ok(0) => host_eof = true,
                Ok(n) => host_received.extend_from_slice(&bytes[..n]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => panic!("host read: {error}"),
            }
        }
        sent_after_eof && host_eof
    });
    assert_eq!(host_received, b"after FIN");
}

#[test]
fn guest_reset_during_handshake_reclaims_the_listener_and_host_socket() {
    let listener = listener();
    let key = FlowKey {
        protocol: network::stack::Protocol::Tcp,
        src_addr: GUEST_IP.into(),
        src_port: 49152,
        dst_addr: Ipv4Address::LOCALHOST.into(),
        dst_port: listener.local_addr().unwrap().port(),
    };
    let mut storage = [SocketStorage::EMPTY; 1];
    let mut buffers = [TcpBuffers::<64>::new(); 1];
    let mut proxy = TcpProxy::new(
        Instant::ZERO,
        &mut storage,
        &mut buffers,
        Timeouts::default(),
    )
    .unwrap();
    assert_eq!(
        proxy.ingest(Instant::ZERO, &syn(key), |_| true),
        Ok(IngestOutcome::Queued)
    );
    proxy.clear_outbound();
    let mut peer = None;
    until(|_| {
        peer = accept(&listener);
        peer.is_some()
    });
    let mut reset = syn(key);
    let mut seg = TcpPacket::new_unchecked(&mut reset[34..]);
    seg.set_syn(false);
    seg.set_rst(true);
    seg.set_seq_number(TcpSeqNumber(0x1001));
    seg.fill_checksum(&key.src_addr.into(), &key.dst_addr.into());
    assert_eq!(
        proxy.ingest(Instant::ZERO, &reset, |_| panic!("RST is not a new flow")),
        Ok(IngestOutcome::Queued)
    );
    assert!(proxy.is_empty());
    assert_eq!(peer.as_mut().unwrap().read(&mut [0; 1]).unwrap(), 0);

    let next = FlowKey {
        src_port: 49153,
        ..key
    };
    assert_eq!(
        proxy.ingest(Instant::ZERO, &syn(next), |_| true),
        Ok(IngestOutcome::Queued)
    );
    until(|_| accept(&listener).is_some());
    assert_eq!(proxy.len(), 1);
}

#[test]
fn denial_retransmission_exhaustion_and_timeout_do_not_leak_connections() {
    let listener = listener();
    let key = FlowKey {
        protocol: network::stack::Protocol::Tcp,
        src_addr: GUEST_IP.into(),
        src_port: 49152,
        dst_addr: Ipv4Address::LOCALHOST.into(),
        dst_port: listener.local_addr().unwrap().port(),
    };
    let mut storage = [SocketStorage::EMPTY; 1];
    let mut buffers = [TcpBuffers::<64>::new(); 1];
    let mut proxy = TcpProxy::new(
        Instant::ZERO,
        &mut storage,
        &mut buffers,
        Timeouts::default(),
    )
    .unwrap();
    assert_eq!(
        proxy.ingest(Instant::ZERO, &syn(key), |_| false),
        Ok(IngestOutcome::Denied(key))
    );
    proxy.poll(Instant::ZERO).unwrap();
    assert!(proxy.is_empty());
    assert!(proxy.outbound().is_none());
    assert!(accept(&listener).is_none());

    assert_eq!(
        proxy.ingest(Instant::ZERO, &syn(key), |_| true),
        Ok(IngestOutcome::Queued)
    );
    proxy.clear_outbound(); // discard the ARP request; this guest never completes its handshake
    for _ in 0..4 {
        assert_eq!(
            proxy.ingest(Instant::ZERO, &syn(key), |_| panic!(
                "retransmitted SYN re-admitted"
            )),
            Ok(IngestOutcome::Queued)
        );
        proxy.clear_outbound();
    }
    let other = FlowKey {
        src_addr: Ipv4Address::new(10, 0, 0, 3).into(),
        ..key
    };
    assert_eq!(
        proxy.ingest(Instant::ZERO, &syn(other), |_| true),
        Ok(IngestOutcome::Denied(other))
    );
    assert!(proxy.outbound().is_none());
    assert_eq!(proxy.len(), 1);
    let mut peer = None;
    until(|_| {
        peer = accept(&listener);
        peer.is_some()
    });
    assert!(accept(&listener).is_none());

    proxy.poll(Instant::from_secs(31)).unwrap();
    assert!(proxy.is_empty());
    assert_eq!(peer.as_mut().unwrap().read(&mut [0; 1]).unwrap(), 0);
    proxy.clear_outbound();
    assert_eq!(
        proxy.ingest(Instant::from_secs(31), &syn(other), |_| true),
        Ok(IngestOutcome::Queued)
    );
    assert_eq!(proxy.len(), 1);
    until(|_| accept(&listener).is_some());
}

#[test]
fn loopback_ssh_ingress_transfers_and_half_closes_with_egress_denied() {
    let mut storage = [SocketStorage::EMPTY; 1];
    let mut buffers = [TcpBuffers::<64>::new(); 1];
    let mut proxy = TcpProxy::new(
        Instant::ZERO,
        &mut storage,
        &mut buffers,
        Timeouts::default(),
    )
    .unwrap();
    let port = proxy.listen_ssh(0).unwrap();
    assert!(proxy.listen_ssh(0).is_err());
    let mut host = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    host.set_nonblocking(true).unwrap();
    let mut guest_storage = [SocketStorage::EMPTY; 1];
    let mut guest_buffers = [([0; 1024], [0; 1024])];
    let mut guest = Guest::new(&mut guest_storage, &mut guest_buffers);
    guest.socket(0).listen(22).unwrap();
    let request: Vec<u8> = (0..4096).map(|n| (n % 251) as u8).collect();
    let response: Vec<u8> = request.iter().map(|b| b ^ 0xa5).collect();
    let mut sent = 0;
    let mut replied = 0;
    let mut host_closed = false;
    let mut guest_closed = false;
    let mut guest_received = Vec::new();
    let mut host_received = Vec::new();
    let mut host_eof = false;
    until(|now| {
        guest.step(&mut proxy, now, &mut |_| false);
        if sent < request.len() {
            match host.write(&request[sent..]) {
                Ok(n) => sent += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("host write: {e}"),
            }
        } else if !host_closed {
            host.shutdown(Shutdown::Write).unwrap();
            host_closed = true;
        }
        let socket = guest.socket(0);
        if socket.can_recv() {
            let mut bytes = [0; 73];
            let len = socket.recv_slice(&mut bytes).unwrap();
            guest_received.extend_from_slice(&bytes[..len]);
        }
        if socket.state() == tcp::State::CloseWait && !socket.can_recv() {
            assert_eq!(guest_received, request);
            if socket.can_send() && replied < response.len() {
                replied += socket.send_slice(&response[replied..]).unwrap();
            }
            if replied == response.len() && !guest_closed {
                socket.close();
                guest_closed = true;
            }
        }
        if !host_eof {
            let mut bytes = [0; 59];
            match host.read(&mut bytes) {
                Ok(0) => host_eof = true,
                Ok(n) => host_received.extend_from_slice(&bytes[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("host read: {e}"),
            }
        }
        host_eof
    });
    assert_eq!(host_received, response);
    assert!(guest_closed && host_closed);
    // The active closer can retain TIME-WAIT after application EOF.
    proxy.poll(Instant::from_secs(400)).unwrap();
    assert!(proxy.is_empty());
    // The existence of a host listener grants no guest-initiated host flow.
    let attack = syn(FlowKey {
        protocol: network::stack::Protocol::Tcp,
        src_addr: GUEST_IP.into(),
        src_port: 22,
        dst_addr: Ipv4Address::LOCALHOST.into(),
        dst_port: port,
    });
    proxy.clear_outbound();
    assert!(matches!(
        proxy.ingest(Instant::from_secs(10), &attack, |_| false),
        Ok(IngestOutcome::Denied(_))
    ));
}

#[test]
fn ipv6_tcp_uses_ndp_and_complete_dual_stack_flow_identity() {
    let listener = TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut storage = [SocketStorage::EMPTY; 1];
    let mut buffers = [TcpBuffers::<128>::new(); 1];
    let mut proxy = TcpProxy::new(
        Instant::ZERO,
        &mut storage,
        &mut buffers,
        Timeouts::default(),
    )
    .unwrap();
    let mut guest_storage = [SocketStorage::EMPTY; 1];
    let mut guest_buffers = [([0; 1024], [0; 1024])];
    let mut guest = Guest::new(&mut guest_storage, &mut guest_buffers);
    let source = Ipv6Address::new(0xfd00, 0x7664, 0, 0, 0, 0, 0, 2);
    guest
        .sockets
        .get_mut::<tcp::Socket>(guest.handles[0])
        .connect(
            guest.iface.context(),
            (Ipv6Address::LOCALHOST, port),
            (source, 49000),
        )
        .unwrap();
    let expected = FlowKey {
        protocol: network::stack::Protocol::Tcp,
        src_addr: source.into(),
        src_port: 49000,
        dst_addr: Ipv6Address::LOCALHOST.into(),
        dst_port: port,
    };
    let mut peer = None;
    let mut sent = false;
    let mut received = Vec::new();
    let mut reply = Vec::new();
    until(|now| {
        guest.step(&mut proxy, now, &mut |key| {
            assert_eq!(*key, expected);
            true
        });
        if peer.is_none() {
            peer = accept(&listener);
        }
        let socket = guest.socket(0);
        if socket.can_send() && !sent {
            socket.send_slice(b"IPv6 TCP request").unwrap();
            sent = true;
        }
        if socket.can_recv() {
            let mut bytes = [0; 64];
            let len = socket.recv_slice(&mut bytes).unwrap();
            reply.extend_from_slice(&bytes[..len]);
        }
        if let Some(peer) = &mut peer {
            let mut bytes = [0; 64];
            match peer.read(&mut bytes) {
                Ok(n) if n != 0 => {
                    received.extend_from_slice(&bytes[..n]);
                    peer.write_all(&bytes[..n]).unwrap();
                }
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("IPv6 host receive: {e}"),
            }
        }
        reply == b"IPv6 TCP request"
    });
    assert_eq!(received, b"IPv6 TCP request");
}

#[cfg(feature = "runtime")]
#[test]
fn executable_dns_udp_answer_and_truncated_reply_retry_over_tcp() {
    use network::stack::{Protocol, datagram::Output};
    use smoltcp::wire::UdpPacket;
    let listener = listener();
    let port = listener.local_addr().unwrap().port();
    let upstream = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    upstream.set_nonblocking(true).unwrap();
    let mut backend = runtime::Backend::start(&[
        format!("--allow-tcp=127.0.0.1:{port}"),
        format!("--allow-udp=127.0.0.1:{port}"),
    ]);
    let mut link = runtime::Link::new(backend.connect());
    let mut storage = [SocketStorage::EMPTY; 1];
    let mut buffers = [([0; 1024], [0; 1024])];
    let mut guest = Guest::new(&mut storage, &mut buffers);
    let query =
        b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x04test\x00\x00\x01\x00\x01";
    let mut answer = query.to_vec();
    answer[2..4].copy_from_slice(&[0x81, 0x80]);
    answer[7] = 1;
    answer.extend_from_slice(b"\xc0\x0c\x00\x01\x00\x01\x00\x00\x00\x3c\x00\x04\xc0\x00\x02\x2a");
    let mut truncated = query.to_vec();
    truncated[2..4].copy_from_slice(&[0x83, 0x80]);
    let mut udp_output = Output::new();
    let mut wire = [0; 1514];
    let mut queries = 0;
    let mut udp_replies = 0;
    let mut peer = None;
    let mut request = Vec::new();
    let mut reply = Vec::new();
    let mut tcp_sent = false;
    let mut tcp_replied = false;
    until(|now| {
        if queries == udp_replies && queries < 2 {
            udp_output.data[8..8 + query.len()].copy_from_slice(query);
            udp_output
                .start(
                    FlowKey {
                        protocol: Protocol::Udp,
                        src_addr: Ipv4Address::LOCALHOST.into(),
                        src_port: port,
                        dst_addr: GUEST_IP.into(),
                        dst_port: 48000,
                    },
                    GW_MAC,
                    query.len(),
                )
                .unwrap();
            let len = udp_output.emit(&mut wire).unwrap();
            wire[6..12].copy_from_slice(&GUEST_MAC.0);
            guest.device.outgoing.push_back(wire[..len].to_vec());
            queries += 1;
        }
        guest.iface.poll(now, &mut guest.device, &mut guest.sockets);
        link.step(&mut guest.device.outgoing, &mut guest.device.incoming);
        if guest
            .device
            .incoming
            .front()
            .is_some_and(|f| f.len() > 42 && f[23] == 17)
        {
            let frame = guest.device.incoming.pop_front().unwrap();
            let packet = UdpPacket::new_checked(&frame[34..]).unwrap();
            assert_eq!(packet.src_port(), port);
            assert_eq!(
                packet.payload(),
                if udp_replies == 0 {
                    &answer[..]
                } else {
                    &truncated[..]
                }
            );
            udp_replies += 1;
            if udp_replies == 2 {
                assert!(packet.payload()[2] & 2 != 0, "TC requests TCP retry");
                guest.connect(0, port, 49000);
            }
        }
        let mut bytes = [0; 512];
        match upstream.recv_from(&mut bytes) {
            Ok((len, from)) => {
                assert_eq!(&bytes[..len], query);
                upstream
                    .send_to(if queries == 1 { &answer } else { &truncated }, from)
                    .unwrap();
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => panic!("DNS UDP: {e}"),
        }
        if peer.is_none() {
            peer = accept(&listener);
        }
        let socket = guest.socket(0);
        if socket.can_send() && !tcp_sent {
            let mut framed = (query.len() as u16).to_be_bytes().to_vec();
            framed.extend_from_slice(query);
            assert_eq!(socket.send_slice(&framed).unwrap(), framed.len());
            tcp_sent = true;
        }
        if socket.can_recv() {
            let n = socket.recv_slice(&mut bytes).unwrap();
            reply.extend_from_slice(&bytes[..n]);
        }
        if let Some(peer) = &mut peer {
            match peer.read(&mut bytes) {
                Ok(n) => request.extend_from_slice(&bytes[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("DNS TCP: {e}"),
            }
            if request.len() == query.len() + 2 && !tcp_replied {
                assert_eq!(&request[2..], query);
                assert_eq!(
                    u16::from_be_bytes(request[..2].try_into().unwrap()) as usize,
                    query.len()
                );
                let mut framed = (answer.len() as u16).to_be_bytes().to_vec();
                framed.extend_from_slice(&answer);
                peer.write_all(&framed).unwrap();
                tcp_replied = true;
            }
        }
        reply.len() == answer.len() + 2
    });
    assert_eq!(&reply[2..], answer);
    assert_eq!(udp_replies, 2);
    drop(link);
    assert!(backend.wait().success());
}

#[cfg(feature = "runtime")]
#[test]
fn executable_zone_host_hole_forwards_only_the_declared_tcp_port() {
    let listener = listener();
    let port = listener.local_addr().unwrap().port();
    for zone in ["none", "wan", "lan", "full"] {
        let mut backend = runtime::Backend::start(&[format!("--zone={zone}")]);
        let mut link = backend.connect();
        let packet = syn(FlowKey {
            protocol: network::stack::Protocol::Tcp,
            src_addr: GUEST_IP.into(),
            src_port: 49152,
            dst_addr: Ipv4Address::LOCALHOST.into(),
            dst_port: port,
        });
        let mut wire = (packet.len() as u32).to_be_bytes().to_vec();
        wire.extend_from_slice(&packet);
        link.write_all(&wire).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            accept(&listener).is_none(),
            "built-in {zone} has no loopback map"
        );
        drop(link);
        assert!(backend.wait().success());
    }
    let mut backend =
        runtime::Backend::start(&["--zone=none".into(), format!("--host-port={port}:tcp")]);
    let mut link = runtime::Link::new(backend.connect());
    let mut storage = [SocketStorage::EMPTY; 1];
    let mut buffers = [([0; 1024], [0; 1024])];
    let mut guest = Guest::new(&mut storage, &mut buffers);
    let gateway = network::stack::netstack::GATEWAY_IP;
    guest
        .sockets
        .get_mut::<tcp::Socket>(guest.handles[0])
        .connect(guest.iface.context(), (gateway, port), 49152)
        .unwrap();
    let mut accepted = None;
    until(|now| {
        guest.iface.poll(now, &mut guest.device, &mut guest.sockets);
        link.step(&mut guest.device.outgoing, &mut guest.device.incoming);
        if accepted.is_none() {
            accepted = accept(&listener);
        }
        accepted.is_some() && guest.socket(0).state() == tcp::State::Established
    });
    drop(link);
    assert!(backend.wait().success());
}
