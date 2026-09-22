use network::stack::frame::{Decoded, MAX_FRAME_LEN, PendingFrameWrite, WriteEvent, decode};
use network::stack::netstack::IngestOutcome;
use network_linux::io::{Errno, UnixListener, UnixStream, monotonic_now};
use network_linux::monitor::{MAX_RECORD_LEN, Monitor};
use network_linux::reactor::{Error, Observation, Observer, Reactor, State};
use network_linux::tcp::{TcpBuffers, TcpProxy, Timeouts};
use smoltcp::iface::SocketStorage;
use smoltcp::time::Instant;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol,
    EthernetRepr, Ipv4Address,
};
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream as Peer;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "virtdev-reactor-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("network.sock")
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn pair() -> (Directory, UnixStream, Peer) {
    let directory = Directory::new();
    let path = directory.socket();
    let listener = UnixListener::bind(path.as_os_str().as_encoded_bytes()).unwrap();
    assert!(matches!(listener.accept(), Err(Errno::EAGAIN)));
    assert!(matches!(
        UnixListener::bind(path.as_os_str().as_encoded_bytes()),
        Err(Errno::EADDRINUSE)
    ));
    let peer = Peer::connect(path).unwrap();
    peer.set_nonblocking(true).unwrap();
    let stream = listener.accept().unwrap();
    (directory, stream, peer)
}

#[derive(Default)]
struct Seen(Vec<(Observation, Vec<u8>)>);

impl Observer for Seen {
    fn frame(&mut self, _: Instant, observation: Observation, frame: &[u8]) {
        self.0.push((observation, frame.to_vec()));
    }
}

fn arp() -> Vec<u8> {
    let mac = EthernetAddress([2, 0, 0, 0, 0, 2]);
    let arp = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Request,
        source_hardware_addr: mac,
        source_protocol_addr: Ipv4Address::new(10, 0, 0, 2),
        target_hardware_addr: EthernetAddress::BROADCAST,
        target_protocol_addr: Ipv4Address::new(10, 0, 0, 1),
    };
    let eth = EthernetRepr {
        src_addr: mac,
        dst_addr: EthernetAddress::BROADCAST,
        ethertype: EthernetProtocol::Arp,
    };
    let mut bytes = vec![0; eth.buffer_len() + arp.buffer_len()];
    eth.emit(&mut EthernetFrame::new_unchecked(&mut bytes[..]));
    arp.emit(&mut ArpPacket::new_unchecked(&mut bytes[14..]));
    bytes
}

fn wire(frame: &[u8]) -> Vec<u8> {
    let mut bytes = (frame.len() as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(frame);
    bytes
}

#[test]
fn real_stream_split_and_coalesced_frames_are_observed_once() {
    let (_directory, stream, mut peer) = pair();
    let mut storage = [SocketStorage::EMPTY; 1];
    let mut buffers = [TcpBuffers::<64>::new()];
    let mut proxy = TcpProxy::new(
        Instant::ZERO,
        &mut storage,
        &mut buffers,
        Timeouts::default(),
    )
    .unwrap();
    let mut reactor = Reactor::new(stream, &proxy).unwrap();
    let mut seen = Seen::default();
    let mut deny = |_: &network::stack::FlowKey| false;
    let frame = arp();
    let packet = wire(&frame);
    for split in 1..packet.len() {
        peer.write_all(&packet[..split]).unwrap();
        assert_eq!(
            reactor.drive(Instant::ZERO, &mut proxy, &mut deny, &mut seen),
            Ok(State::Idle)
        );
        assert_eq!(seen.0.len(), 2 * (split - 1));
        peer.write_all(&packet[split..]).unwrap();
        assert_eq!(
            reactor.drive(Instant::ZERO, &mut proxy, &mut deny, &mut seen),
            Ok(State::Idle)
        );
        assert_eq!(seen.0.len(), 2 * split);
        let mut reply = vec![0; packet.len()];
        peer.read_exact(&mut reply).unwrap();
        let Decoded::Complete { payload, .. } = decode(&reply) else {
            panic!("complete ARP reply")
        };
        let eth = EthernetFrame::new_checked(payload).unwrap();
        assert_eq!(
            ArpPacket::new_checked(eth.payload()).unwrap().operation(),
            ArpOperation::Reply
        );
    }
    let before = seen.0.len();
    let mut batch = packet.clone();
    batch.extend_from_slice(&packet);
    peer.write_all(&batch).unwrap();
    reactor
        .drive(Instant::ZERO, &mut proxy, &mut deny, &mut seen)
        .unwrap();
    assert_eq!(seen.0.len(), before + 4);
    assert!(
        seen.0
            .iter()
            .filter(|(event, _)| matches!(event, Observation::Ingress(_)))
            .all(
                |(event, bytes)| *event == Observation::Ingress(IngestOutcome::Queued)
                    && *bytes == frame
            )
    );
    peer.shutdown(Shutdown::Write).unwrap();
    assert_eq!(
        reactor.drive(Instant::ZERO, &mut proxy, &mut deny, &mut seen),
        Ok(State::Closed)
    );
}

#[test]
fn framing_errors_close_the_link_without_admission() {
    let packet = wire(&arp());
    for bytes in [
        vec![0],
        vec![0, 0, 0],
        packet[..packet.len() - 1].to_vec(),
        (MAX_FRAME_LEN as u32 + 1).to_be_bytes().to_vec(),
        u32::MAX.to_be_bytes().to_vec(),
    ] {
        let (_directory, stream, mut peer) = pair();
        let mut storage = [SocketStorage::EMPTY; 1];
        let mut buffers = [TcpBuffers::<64>::new()];
        let mut proxy = TcpProxy::new(
            Instant::ZERO,
            &mut storage,
            &mut buffers,
            Timeouts::default(),
        )
        .unwrap();
        let mut reactor = Reactor::new(stream, &proxy).unwrap();
        peer.write_all(&bytes).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        let expected = if bytes.len() == 4 {
            Error::OversizedFrame
        } else {
            Error::TruncatedFrame
        };
        assert_eq!(
            reactor.drive(
                Instant::ZERO,
                &mut proxy,
                &mut |_| panic!("invalid input cannot admit a host flow"),
                &mut ()
            ),
            Err(expected)
        );
        assert!(proxy.is_empty());
    }
}

#[test]
fn blocked_output_retains_input_and_wakes_only_when_capacity_returns() {
    let (_directory, stream, mut peer) = pair();
    // Small real kernel send buffer forces output backpressure well before the
    // input side fills. SO_SNDBUF = 7 in Linux asm-generic/socket.h.
    let size = 4096i32;
    unsafe {
        linux::system_calls::setsockopt(
            stream.descriptor(),
            linux::definitions::SOL_SOCKET,
            7,
            std::ptr::from_ref(&size).cast(),
            4,
        )
        .unwrap()
    };
    let mut storage = [SocketStorage::EMPTY; 1];
    let mut buffers = [TcpBuffers::<64>::new()];
    let mut proxy = TcpProxy::new(
        Instant::ZERO,
        &mut storage,
        &mut buffers,
        Timeouts::default(),
    )
    .unwrap();
    let mut reactor = Reactor::new(stream, &proxy).unwrap();
    let mut seen = Seen::default();
    let mut deny = |_: &network::stack::FlowKey| false;
    let packet = wire(&arp());
    let mut count = 0;
    for _ in 0..100 {
        peer.write_all(&packet).unwrap();
        count += 1;
        reactor
            .drive(Instant::ZERO, &mut proxy, &mut deny, &mut seen)
            .unwrap();
        if proxy.outbound().is_some() {
            break;
        }
    }
    assert!(proxy.outbound().is_some(), "real output buffer is full");
    peer.write_all(&packet).unwrap();
    count += 1;
    assert_eq!(
        reactor.drive(Instant::ZERO, &mut proxy, &mut deny, &mut seen),
        Ok(State::Idle)
    );
    let observations = seen.0.len();
    assert!(
        seen.0
            .iter()
            .filter(|(event, _)| *event == Observation::Egress)
            .count()
            < seen
                .0
                .iter()
                .filter(|(event, _)| matches!(event, Observation::Ingress(_)))
                .count(),
        "blocked frame must not be observed as sent"
    );
    let start = std::time::Instant::now();
    reactor
        .wait(Instant::ZERO, proxy.poll_at(Instant::ZERO), 30)
        .unwrap();
    assert!(
        start.elapsed() >= Duration::from_millis(20),
        "blocked input/output must not spin"
    );
    assert_eq!(seen.0.len(), observations);
    let mut received = Vec::new();
    for _ in 0..2000 {
        // Deliberately read only three bytes, splitting both prefix and payload.
        let mut bytes = [0; 3];
        match peer.read(&mut bytes) {
            Ok(n) => received.extend_from_slice(&bytes[..n]),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            result => panic!("unexpected read: {result:?}"),
        }
        reactor
            .drive(Instant::ZERO, &mut proxy, &mut deny, &mut seen)
            .unwrap();
        if received.len() == count * packet.len() {
            break;
        }
    }
    assert_eq!(received.len(), count * packet.len());
    assert_eq!(
        seen.0
            .iter()
            .filter(|(event, _)| matches!(event, Observation::Ingress(_)))
            .count(),
        count
    );
    assert_eq!(
        seen.0
            .iter()
            .filter(|(event, _)| *event == Observation::Egress)
            .count(),
        count
    );
    while !received.is_empty() {
        let Decoded::Complete { payload, consumed } = decode(&received) else {
            panic!("complete retained reply")
        };
        let eth = EthernetFrame::new_checked(payload).unwrap();
        assert_eq!(
            ArpPacket::new_checked(eth.payload()).unwrap().operation(),
            ArpOperation::Reply
        );
        received.drain(..consumed);
    }
}

#[test]
fn listener_preserves_existing_paths_and_clock_never_reverses() {
    let directory = Directory::new();
    let path = directory.socket();
    std::fs::write(&path, b"owned by another launch").unwrap();
    assert!(UnixListener::bind(path.as_os_str().as_encoded_bytes()).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"owned by another launch");
    for path in [&b"relative"[..], &b"/tmp/a\0b"[..], &[b'/'; 108][..]] {
        assert!(matches!(UnixListener::bind(path), Err(Errno::EINVAL)));
    }
    let first = monotonic_now().unwrap();
    std::thread::sleep(Duration::from_millis(2));
    assert!(monotonic_now().unwrap() >= first);
}

#[test]
fn inspection_reports_frames_outcomes_and_capture_loss_without_blocking() {
    let directory = Directory::new();
    let path = directory.0.join("inspection.sock");
    let sink = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
    sink.set_nonblocking(true).unwrap();
    let mut monitor = Monitor::new(Some(path.as_os_str().as_encoded_bytes())).unwrap();
    let frame = arp();
    let now = Instant::from_micros(1234567);
    monitor.frame(
        now,
        Observation::Ingress(IngestOutcome::DroppedInvalidSource),
        &frame,
    );
    let mut record = [0; MAX_RECORD_LEN];
    let n = sink.recv(&mut record).unwrap();
    assert_eq!(n, 32 + frame.len());
    assert_eq!(&record[..4], b"VDN1");
    assert_eq!(u64::from_le_bytes(record[4..12].try_into().unwrap()), 1);
    assert_eq!(
        u64::from_le_bytes(record[12..20].try_into().unwrap()),
        1234567
    );
    assert_eq!(&record[28..30], &[0, 3]);
    assert_eq!(&record[32..n], frame);
    let clock = std::time::Instant::now();
    for _ in 0..1000 {
        monitor.frame(now, Observation::Egress, &frame);
    }
    assert!(clock.elapsed() < Duration::from_secs(1));
    let drops = monitor.counters().capture_drops;
    assert!(
        drops > 0,
        "a full kernel datagram queue loses capture records"
    );
    while sink.recv(&mut record).is_ok() {}
    monitor.frame(now, Observation::Egress, &frame);
    let n = sink.recv(&mut record).unwrap();
    assert_eq!(u64::from_le_bytes(record[4..12].try_into().unwrap()), 1002);
    assert_eq!(
        u64::from_le_bytes(record[20..28].try_into().unwrap()),
        drops
    );
    assert_eq!(&record[28..30], &[1, 0]);
    assert_eq!(&record[32..n], frame);
    drop(sink);
    monitor.frame(now, Observation::Egress, &frame);
    let counters = monitor.counters();
    assert_eq!(counters.capture_drops, drops + 1);
    assert_eq!(counters.ingress_frames, 1);
    assert_eq!(counters.invalid_frames, 1);
    assert_eq!(counters.ingress_bytes, frame.len() as u64);
    assert_eq!(counters.egress_frames, 1002);
}

#[test]
fn vectored_frame_send_resumes_every_prefix_and_payload_offset() {
    let (_directory, mut stream, mut peer) = pair();
    let payload: Vec<u8> = (0..32).collect();
    for frame in [&[][..], &payload[..]] {
        let expected = wire(frame);
        for offset in 0..expected.len() {
            if offset != 0 {
                assert_eq!(stream.send(&expected[..offset]), Ok(offset));
            }
            let mut pending = PendingFrameWrite::new(frame).unwrap();
            pending.apply_write(WriteEvent::Written(offset)).unwrap();
            let (prefix, payload) = pending.parts();
            let sent = stream.send_parts(prefix, payload).unwrap();
            assert_eq!(sent, expected.len() - offset);
            pending.apply_write(WriteEvent::Written(sent)).unwrap();
            assert!(pending.is_complete());
            let mut received = vec![0; expected.len()];
            peer.read_exact(&mut received).unwrap();
            assert_eq!(received, expected);
        }
    }
}

#[test]
fn vectored_send_reports_short_writes_eagain_and_closed_peers() {
    let (_directory, mut stream, mut peer) = pair();
    let size = 4096i32;
    // SAFETY: readable initialized Linux SO_SNDBUF value for an owned socket.
    unsafe {
        linux::system_calls::setsockopt(
            stream.descriptor(),
            linux::definitions::SOL_SOCKET,
            7,
            std::ptr::from_ref(&size).cast(),
            4,
        )
        .unwrap();
    }
    // Large slices force real short writes on either side of a vector boundary.
    // Framed writes use the same cursor, covered at every offset above.
    for prefix_len in [4, 65536] {
        let expected: Vec<u8> = (0..131072).map(|n| (n % 251) as u8).collect();
        let sent = stream
            .send_parts(&expected[..prefix_len], &expected[prefix_len..])
            .unwrap();
        assert!(sent > 0 && sent < expected.len());
        assert_eq!(stream.send_parts(&[1], &[2]), Err(Errno::EAGAIN));
        let mut received = vec![0; sent];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(received, expected[..sent]);
    }
    drop(peer);
    assert_eq!(stream.send_parts(&[1], &[2]), Err(Errno::EPIPE));
}
