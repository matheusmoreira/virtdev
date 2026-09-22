use network::stack::{
    FlowKey, Protocol,
    datagram::{self, Assembly, Identity, Output, Part},
    netstack::{GATEWAY_MAC, IngestOutcome, NetStack},
};
use network_linux::udp::UdpProxy;
use smoltcp::{time::Instant, wire::*};
use std::{
    io::ErrorKind,
    net::{IpAddr, UdpSocket},
    time::{Duration, Instant as Clock},
};

const MAC: EthernetAddress = EthernetAddress([2, 0, 0, 0, 0, 2]);

fn key(v6: bool, port: u16) -> FlowKey {
    FlowKey {
        protocol: Protocol::Udp,
        src_addr: if v6 {
            Ipv6Address::new(0xfd00, 0x7664, 0, 0, 0, 0, 0, 2).into()
        } else {
            Ipv4Address::new(10, 0, 0, 2).into()
        },
        src_port: 49000,
        dst_addr: if v6 {
            Ipv6Address::LOCALHOST.into()
        } else {
            Ipv4Address::LOCALHOST.into()
        },
        dst_port: port,
    }
}

fn frames(key: FlowKey, payload: &[u8]) -> Vec<Vec<u8>> {
    let mut output = Output::new();
    output.data[8..8 + payload.len()].copy_from_slice(payload);
    output
        .start(
            FlowKey {
                src_addr: key.dst_addr,
                src_port: key.dst_port,
                dst_addr: key.src_addr,
                dst_port: key.src_port,
                ..key
            },
            GATEWAY_MAC,
            payload.len(),
        )
        .unwrap();
    let mut result = Vec::new();
    let mut frame = [0; 1514];
    while let Some(len) = output.emit(&mut frame) {
        frame[6..12].copy_from_slice(&MAC.0);
        result.push(frame[..len].to_vec());
    }
    result
}

fn response_part(frame: &[u8]) -> Part<'_> {
    let eth = EthernetFrame::new_checked(frame).unwrap();
    assert_eq!(eth.dst_addr(), MAC);
    let (src, dst, id, offset, more, data) = if eth.ethertype() == EthernetProtocol::Ipv4 {
        let ip = Ipv4Packet::new_checked(&frame[14..]).unwrap();
        assert!(ip.verify_checksum());
        (
            ip.src_addr().into(),
            ip.dst_addr().into(),
            u32::from(ip.ident()),
            usize::from(ip.frag_offset()),
            ip.more_frags(),
            &frame[34..],
        )
    } else {
        let ip = Ipv6Packet::new_checked(&frame[14..]).unwrap();
        if ip.next_header() == IpProtocol::Ipv6Frag {
            let offset = u16::from_be_bytes(frame[56..58].try_into().unwrap());
            (
                ip.src_addr().into(),
                ip.dst_addr().into(),
                u32::from_be_bytes(frame[58..62].try_into().unwrap()),
                usize::from(offset & !7),
                offset & 1 != 0,
                &frame[62..],
            )
        } else {
            (
                ip.src_addr().into(),
                ip.dst_addr().into(),
                0,
                0,
                false,
                &frame[54..],
            )
        }
    };
    Part {
        identity: Identity {
            src,
            dst,
            mac: MAC,
            id,
        },
        offset,
        more,
        fragmented: more || offset != 0,
        dont_fragment: false,
        data,
    }
}

fn exchange(v6: bool) {
    let address: IpAddr = if v6 { "::1" } else { "127.0.0.1" }.parse().unwrap();
    let host = UdpSocket::bind((address, 0)).unwrap();
    host.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let key = key(v6, host.local_addr().unwrap().port());
    let mut proxy = UdpProxy::<2>::new().unwrap();
    let mut stack = NetStack::new(Instant::ZERO);
    for len in [0, 1, 1232, 1472, 1473, 8192, 65507] {
        let request: Vec<u8> = (0..len).map(|n| (n % 251) as u8).collect();
        let reply: Vec<u8> = request.iter().map(|b| b ^ 0x5a).collect();
        let mut request_frames = frames(key, &request);
        request_frames.reverse(); // Real assembly must accept out-of-order fragments.
        for frame in request_frames {
            assert_eq!(
                proxy.ingest(Instant::ZERO, &frame, |k| *k == key),
                Some(IngestOutcome::Queued)
            );
        }
        let mut data = vec![0; 65535];
        let (received, peer) = host.recv_from(&mut data).unwrap();
        assert_eq!(&data[..received], request);
        // Connected socket must reject data from a different peer port.
        let other = UdpSocket::bind((address, 0)).unwrap();
        other.send_to(b"wrong peer", peer).unwrap();
        host.send_to(&reply, peer).unwrap();
        let mut assembly = Assembly::new();
        let start = Clock::now();
        loop {
            assert!(start.elapsed() < Duration::from_secs(2));
            proxy.poll(Instant::ZERO, &mut stack).unwrap();
            if let Some(frame) = stack.outbound() {
                let part = response_part(frame);
                let data = if part.fragmented {
                    assembly.push(Instant::ZERO, &part).unwrap()
                } else {
                    Some(part.data)
                };
                if let Some(data) = data {
                    let received_key = datagram::udp_key(part.identity, data).unwrap();
                    assert_eq!(received_key.src_addr, key.dst_addr);
                    assert_eq!(received_key.src_port, key.dst_port);
                    assert_eq!(&data[8..], reply);
                    stack.clear_outbound();
                    break;
                }
                stack.clear_outbound();
            }
        }
    }
    assert_eq!(proxy.len(), 1);
    proxy.poll(Instant::from_secs(61), &mut stack).unwrap();
    assert!(proxy.is_empty());
}

#[test]
fn ipv4_udp_preserves_empty_full_sized_and_fragmented_datagrams() {
    exchange(false);
}
#[test]
fn ipv6_udp_preserves_empty_full_sized_and_fragmented_datagrams() {
    exchange(true);
}

#[test]
fn udp_denial_complete_identity_exhaustion_and_reuse() {
    let host = UdpSocket::bind("127.0.0.1:0").unwrap();
    host.set_nonblocking(true).unwrap();
    let mut proxy = UdpProxy::<2>::new().unwrap();
    let key = key(false, host.local_addr().unwrap().port());
    let frame = frames(key, b"one").remove(0);
    assert_eq!(
        proxy.ingest(Instant::ZERO, &frame, |_| false),
        Some(IngestOutcome::Denied(key))
    );
    assert_eq!(
        host.recv(&mut [0; 10]).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    assert_eq!(
        proxy.ingest(Instant::ZERO, &frame, |_| true),
        Some(IngestOutcome::Queued)
    );
    let mut data = [0; 10];
    let (_, first) = host.recv_from(&mut data).unwrap();
    let next = FlowKey {
        src_port: key.src_port + 1,
        ..key
    };
    assert_eq!(
        proxy.ingest(Instant::ZERO, &frames(next, b"two")[0], |_| true),
        Some(IngestOutcome::Queued)
    );
    let (_, second) = host.recv_from(&mut data).unwrap();
    assert_ne!(first, second);
    let other = FlowKey {
        src_addr: Ipv4Address::new(10, 0, 0, 3).into(),
        ..key
    };
    assert_eq!(
        proxy.ingest(Instant::ZERO, &frames(other, b"full")[0], |_| true),
        Some(IngestOutcome::Denied(other))
    );
    assert_eq!(
        proxy.ingest(Instant::from_secs(61), &frames(other, b"reuse")[0], |_| {
            true
        }),
        Some(IngestOutcome::Queued)
    );
    assert_eq!(host.recv(&mut data).unwrap(), 5);
    assert_eq!(proxy.len(), 1);
}

#[test]
fn fragments_overlap_expire_and_do_not_open_hosts_early() {
    let host = UdpSocket::bind("127.0.0.1:0").unwrap();
    host.set_nonblocking(true).unwrap();
    let mut proxy = UdpProxy::<1>::new().unwrap();
    let key = key(false, host.local_addr().unwrap().port());
    let frame = frames(key, &[42; 8192]);
    assert_eq!(
        proxy.ingest(Instant::ZERO, &frame[0], |_| panic!("partial admission")),
        Some(IngestOutcome::Queued)
    );
    assert!(proxy.is_empty());
    assert_eq!(
        host.recv(&mut [0; 1]).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    assert_eq!(
        proxy.ingest(Instant::ZERO, &frame[0], |_| true),
        Some(IngestOutcome::DroppedInvalidDestination)
    );
    assert!(proxy.is_empty());
    for (index, f) in frame.iter().enumerate() {
        let now = if index == 0 {
            Instant::ZERO
        } else {
            Instant::from_secs(31)
        };
        proxy.ingest(now, f, |_| panic!("expired assembly must not admit"));
    }
    assert!(proxy.is_empty());
}

#[test]
fn admitted_udp_refusal_returns_a_checked_icmp_error_in_both_families() {
    for v6 in [false, true] {
        let addr = if v6 { "[::1]:0" } else { "127.0.0.1:0" };
        let reservation = UdpSocket::bind(addr).unwrap();
        let port = reservation.local_addr().unwrap().port();
        drop(reservation);
        let key = key(v6, port);
        let mut proxy = UdpProxy::<1>::new().unwrap();
        let mut stack = NetStack::new(Instant::ZERO);
        assert_eq!(
            proxy.ingest(Instant::ZERO, &frames(key, b"refuse")[0], |_| true),
            Some(IngestOutcome::Queued)
        );
        let start = Clock::now();
        loop {
            assert!(start.elapsed() < Duration::from_secs(1));
            proxy.poll(Instant::ZERO, &mut stack).unwrap();
            if let Some(frame) = stack.outbound() {
                // The embedded IP length describes the original datagram;
                // ICMP quotes just its header and first eight transport bytes.
                // smoltcp's high-level decoder requires a complete embedded IP
                // packet, so validate this valid truncated quote independently.
                let (header, quote) = if v6 {
                    let ip = Ipv6Packet::new_checked(&frame[14..]).unwrap();
                    let icmp = Icmpv6Packet::new_checked(&frame[54..]).unwrap();
                    assert!(icmp.verify_checksum(&ip.src_addr(), &ip.dst_addr()));
                    assert_eq!(
                        icmp.msg_type(),
                        smoltcp::wire::Icmpv6Message::DstUnreachable
                    );
                    assert_eq!(icmp.msg_code(), 4);
                    let original = Ipv6Packet::new_unchecked(&frame[62..]);
                    assert_eq!(IpAddress::Ipv6(original.dst_addr()), key.dst_addr);
                    (62, 102)
                } else {
                    let icmp = Icmpv4Packet::new_checked(&frame[34..]).unwrap();
                    assert!(icmp.verify_checksum());
                    assert_eq!(
                        icmp.msg_type(),
                        smoltcp::wire::Icmpv4Message::DstUnreachable
                    );
                    assert_eq!(icmp.msg_code(), 3);
                    let original = Ipv4Packet::new_unchecked(&frame[42..]);
                    assert!(original.verify_checksum());
                    assert_eq!(IpAddress::Ipv4(original.dst_addr()), key.dst_addr);
                    (42, 62)
                };
                assert!(quote > header);
                assert_eq!(
                    u16::from_be_bytes(frame[quote..quote + 2].try_into().unwrap()),
                    key.src_port
                );
                assert_eq!(
                    u16::from_be_bytes(frame[quote + 2..quote + 4].try_into().unwrap()),
                    key.dst_port
                );
                break;
            }
        }
    }
}

#[test]
fn guest_fragmentation_permission_survives_parsing() {
    let mut small = frames(key(false, 9000), &[7; 16]).remove(0);
    assert!(!datagram::parse(&small).unwrap().unwrap().dont_fragment);
    let mut ip = Ipv4Packet::new_unchecked(&mut small[14..]);
    ip.set_dont_frag(true);
    ip.fill_checksum();
    assert!(datagram::parse(&small).unwrap().unwrap().dont_fragment);
    let mut ip = Ipv4Packet::new_unchecked(&mut small[14..]);
    ip.set_more_frags(true);
    ip.fill_checksum();
    assert!(datagram::parse(&small).is_err());
    assert!(
        datagram::parse(&frames(key(true, 9000), &[7; 16])[0])
            .unwrap()
            .unwrap()
            .dont_fragment
    );
    for v6 in [false, true] {
        for frame in frames(key(v6, 9000), &[7; 2000]) {
            let part = datagram::parse(&frame).unwrap().unwrap();
            assert!(part.fragmented);
            assert!(!part.dont_fragment);
        }
    }
}

#[test]
fn ready_udp_peers_resume_fairly_after_output_backpressure_and_expire() {
    use network_linux::io::{Event, Poller};
    let host = UdpSocket::bind("127.0.0.1:0").unwrap();
    host.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let mut proxy = UdpProxy::<3>::new().unwrap();
    let mut stack = NetStack::new(Instant::ZERO);
    let base = key(false, host.local_addr().unwrap().port());
    let mut peers = Vec::new();
    for source in 0..3 {
        let key = FlowKey {
            src_port: base.src_port + source,
            ..base
        };
        assert_eq!(
            proxy.ingest(Instant::ZERO, &frames(key, b"admit")[0], |_| true),
            Some(IngestOutcome::Queued)
        );
        let (_, peer) = host.recv_from(&mut [0; 16]).unwrap();
        peers.push(peer);
    }
    proxy.poll(Instant::ZERO, &mut stack).unwrap();
    let outer = Poller::new().unwrap();
    outer
        .add(proxy.descriptor(), 1, linux::definitions::EPOLLIN)
        .unwrap();
    let mut events = [Event { events: 0, data: 0 }];
    assert_eq!(outer.wait(&mut events, 0), Ok(0));
    // Both ready peers have multiple datagrams. The third remains entirely idle.
    for _ in 0..2 {
        host.send_to(b"first", peers[0]).unwrap();
        host.send_to(b"second", peers[1]).unwrap();
    }
    assert_eq!(outer.wait(&mut events, 1000), Ok(1));
    let mut received = Vec::new();
    for _ in 0..4 {
        for _ in 0..3 {
            proxy.poll(Instant::ZERO, &mut stack).unwrap();
            if stack.outbound().is_some() {
                break;
            }
        }
        let frame = stack.outbound().unwrap().to_vec();
        received.push(response_part(&frame).data[8..].to_vec());
        // Keep one complete output frame blocked. Readiness must not spin or
        // overwrite it, yet cached readiness must survive the disabled watches.
        proxy.poll(Instant::ZERO, &mut stack).unwrap();
        assert_eq!(stack.outbound().unwrap(), frame);
        assert_eq!(outer.wait(&mut events, 0), Ok(0));
        stack.clear_outbound();
    }
    assert_eq!(
        received,
        [
            b"first".to_vec(),
            b"second".to_vec(),
            b"first".to_vec(),
            b"second".to_vec()
        ]
    );
    proxy.poll(Instant::ZERO, &mut stack).unwrap();
    assert!(stack.outbound().is_none());
    assert_eq!(outer.wait(&mut events, 0), Ok(0));
    // A newly queued reply wakes again after EAGAIN consumed cached readiness.
    host.send_to(b"wake", peers[1]).unwrap();
    assert_eq!(outer.wait(&mut events, 1000), Ok(1));
    proxy.poll(Instant::ZERO, &mut stack).unwrap();
    assert_eq!(&response_part(stack.outbound().unwrap()).data[8..], b"wake");
    let blocked = stack.outbound().unwrap().to_vec();
    proxy.poll(Instant::from_secs(61), &mut stack).unwrap();
    assert!(
        proxy.is_empty(),
        "expiry continues during output backpressure"
    );
    assert_eq!(stack.outbound().unwrap(), blocked);
    stack.clear_outbound();
    let replacement = FlowKey {
        src_port: base.src_port + 10,
        ..base
    };
    assert_eq!(
        proxy.ingest(
            Instant::from_secs(61),
            &frames(replacement, b"new")[0],
            |_| true
        ),
        Some(IngestOutcome::Queued)
    );
    host.recv_from(&mut [0; 16]).unwrap();
    proxy.poll(Instant::from_secs(61), &mut stack).unwrap();
    assert!(
        stack.outbound().is_none(),
        "slot reuse has no old readiness or data"
    );
}
