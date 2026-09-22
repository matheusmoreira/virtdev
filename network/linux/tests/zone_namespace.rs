//! Real kernel classification and executable admission, confined to a new
//! unprivileged user/network namespace. Requires util-linux unshare and iproute2.
#![cfg(feature = "runtime")]

#[allow(dead_code)]
#[path = "support/runtime.rs"]
mod runtime;

use network::stack::{Protocol, netstack::GATEWAY_MAC};
use network_linux::route::RouteLookup;
use smoltcp::{phy::ChecksumCapabilities, wire::*};
use std::{
    io::{ErrorKind, Read, Write},
    net::{IpAddr, Shutdown, TcpListener, TcpStream, UdpSocket},
    os::unix::net::{UnixDatagram, UnixStream},
    process::Command,
    time::{Duration, Instant},
};

const TEST: &str = "public_local_zone_admission_and_route_event";
const CHILD: &str = "VIRTDEV_ZONE_TEST_PARENT_NETNS";
const PAYLOAD: &[u8] = b"controlled namespace datagram";

fn ip(args: &[&str]) {
    let result = Command::new("ip").args(args).output().unwrap();
    assert!(
        result.status.success(),
        "ip {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn until<T>(mut attempt: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(result) = attempt() {
            return result;
        }
        assert!(start.elapsed() < Duration::from_secs(2), "timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn packet(destination: IpAddress, protocol: Protocol, port: u16, source_port: u16) -> Vec<u8> {
    let caps = ChecksumCapabilities::default();
    let source: IpAddress = match destination {
        IpAddress::Ipv4(_) => "10.0.0.2",
        IpAddress::Ipv6(_) => "fd00:7664::2",
    }
    .parse()
    .unwrap();
    let tcp = TcpRepr {
        src_port: source_port,
        dst_port: port,
        control: TcpControl::Syn,
        seq_number: TcpSeqNumber(0x1000),
        ack_number: None,
        window_len: 1024,
        window_scale: None,
        max_seg_size: None,
        sack_permitted: false,
        sack_ranges: [None; 3],
        timestamp: None,
        payload: &[],
    };
    let (next, length) = if protocol == Protocol::Tcp {
        (IpProtocol::Tcp, tcp.buffer_len())
    } else {
        (IpProtocol::Udp, 8 + PAYLOAD.len())
    };
    let header = if matches!(source, IpAddress::Ipv4(_)) {
        34
    } else {
        54
    };
    let mut frame = vec![0; header + length];
    EthernetRepr {
        src_addr: EthernetAddress([2, 0, 0, 0, 0, 2]),
        dst_addr: GATEWAY_MAC,
        ethertype: if header == 34 {
            EthernetProtocol::Ipv4
        } else {
            EthernetProtocol::Ipv6
        },
    }
    .emit(&mut EthernetFrame::new_unchecked(&mut frame[..]));
    match (source, destination) {
        (IpAddress::Ipv4(src), IpAddress::Ipv4(dst)) => Ipv4Repr {
            src_addr: src,
            dst_addr: dst,
            next_header: next,
            payload_len: length,
            hop_limit: 64,
        }
        .emit(&mut Ipv4Packet::new_unchecked(&mut frame[14..]), &caps),
        (IpAddress::Ipv6(src), IpAddress::Ipv6(dst)) => Ipv6Repr {
            src_addr: src,
            dst_addr: dst,
            next_header: next,
            payload_len: length,
            hop_limit: 64,
        }
        .emit(&mut Ipv6Packet::new_unchecked(&mut frame[14..])),
        _ => unreachable!(),
    }
    if protocol == Protocol::Tcp {
        tcp.emit(
            &mut TcpPacket::new_unchecked(&mut frame[header..]),
            &source,
            &destination,
            &caps,
        );
    } else {
        UdpRepr {
            src_port: source_port,
            dst_port: port,
        }
        .emit(
            &mut UdpPacket::new_unchecked(&mut frame[header..]),
            &source,
            &destination,
            PAYLOAD.len(),
            |bytes| bytes.copy_from_slice(PAYLOAD),
            &caps,
        );
    }
    frame
}

fn observed(link: &mut UnixStream, monitor: &UnixDatagram, packet: &[u8], allowed: bool) {
    link.write_all(&(packet.len() as u32).to_be_bytes())
        .unwrap();
    link.write_all(packet).unwrap();
    // The outcome is emitted after ingest/admission for this exact frame. A
    // denied assertion cannot pass just because the backend has not run yet.
    until(|| {
        let mut record = [0; 1600];
        match monitor.recv(&mut record) {
            Ok(n) => {
                assert!(n >= 32);
                assert_eq!(&record[..4], b"VDN1");
                assert_eq!(&record[20..28], &[0; 8], "no dropped observations");
                if record[28] == 0 && &record[32..n] == packet {
                    assert_eq!(
                        record[29],
                        if allowed { 0 } else { 1 },
                        "wrong admission outcome"
                    );
                    Some(())
                } else {
                    None
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => None,
            Err(error) => panic!("monitor receive: {error}"),
        }
    });
}

fn tcp_result(listener: &TcpListener, allowed: bool) -> Option<TcpStream> {
    if allowed {
        Some(until(|| match listener.accept() {
            Ok((peer, _)) => Some(peer),
            Err(error) if error.kind() == ErrorKind::WouldBlock => None,
            Err(error) => panic!("host accept: {error}"),
        }))
    } else {
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        None
    }
}

fn udp_result(listener: &UdpSocket, allowed: bool) {
    let mut bytes = [0; 128];
    if allowed {
        let n = until(|| match listener.recv(&mut bytes) {
            Ok(n) => Some(n),
            Err(error) if error.kind() == ErrorKind::WouldBlock => None,
            Err(error) => panic!("host datagram: {error}"),
        });
        assert_eq!(&bytes[..n], PAYLOAD);
    } else {
        assert_eq!(
            listener.recv(&mut bytes).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }
}

fn matrix(address: &str) {
    let host: IpAddr = address.parse().unwrap();
    let destination: IpAddress = address.parse().unwrap();
    for zone in ["none", "wan", "lan", "full", "custom"] {
        // Bind both protocols at the same number, so a protocol-specific hole
        // cannot accidentally pass by matching only the port.
        let tcp = TcpListener::bind((host, 0)).unwrap();
        let port = tcp.local_addr().unwrap().port();
        let udp = UdpSocket::bind((host, port)).unwrap();
        let other_tcp = TcpListener::bind((host, 0)).unwrap();
        let udp_port = other_tcp.local_addr().unwrap().port();
        let udp_hole = UdpSocket::bind((host, udp_port)).unwrap();
        for listener in [&tcp, &other_tcp] {
            listener.set_nonblocking(true).unwrap();
        }
        for listener in [&udp, &udp_hole] {
            listener.set_nonblocking(true).unwrap();
        }
        let custom = zone == "custom";
        let mut options = vec![format!("--zone={}", if custom { "none" } else { zone })];
        if custom {
            options.push(format!("--host-port={port}:tcp"));
            options.push(format!("--host-port={udp_port}:udp"));
        }
        let (mut backend, monitor) = runtime::Backend::monitored(&options);
        let mut link = backend.connect();
        let all = zone == "lan" || zone == "full";
        let mut peers = Vec::new();
        for (index, (protocol, port, allowed)) in [
            (Protocol::Tcp, port, all || custom),
            (Protocol::Udp, port, all),
            (Protocol::Tcp, udp_port, all),
            (Protocol::Udp, udp_port, all || custom),
        ]
        .into_iter()
        .enumerate()
        {
            observed(
                &mut link,
                &monitor,
                &packet(destination, protocol, port, 49000 + index as u16),
                allowed,
            );
            if protocol == Protocol::Tcp {
                if let Some(peer) = tcp_result(if index == 0 { &tcp } else { &other_tcp }, allowed)
                {
                    peers.push(peer);
                }
            } else {
                udp_result(if index == 1 { &udp } else { &udp_hole }, allowed);
            }
        }
        assert!(backend.child.try_wait().unwrap().is_none());
        // Host connections are kept alive until after backend EOF, preventing
        // a peer close from being mistaken for an admission/revocation result.
        link.shutdown(Shutdown::Write).unwrap();
        assert!(backend.wait().success());
        drop(link);
        drop(peers);
        println!("PASS: {address} {zone} TCP/UDP host matrix");
    }
}

fn route_event() {
    let listener = TcpListener::bind(("192.0.2.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (mut backend, monitor) = runtime::Backend::monitored(&["--zone=lan".into()]);
    let mut link = backend.connect();
    observed(
        &mut link,
        &monitor,
        &packet(
            "192.0.2.1".parse().unwrap(),
            Protocol::Tcp,
            listener.local_addr().unwrap().port(),
            50000,
        ),
        true,
    );
    let mut peer = tcp_result(&listener, true).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    assert!(backend.child.try_wait().unwrap().is_none());
    ip(&["route", "add", "203.0.113.0/24", "dev", "lo"]);
    assert!(
        !backend.wait().success(),
        "routing changes must terminate the backend"
    );
    let mut diagnostic = String::new();
    backend
        .child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut diagnostic)
        .unwrap();
    assert!(
        diagnostic.contains("host routing changed; restart required"),
        "{diagnostic}"
    );
    assert_eq!(
        peer.read(&mut [0; 1]).unwrap(),
        0,
        "admitted host connection must close"
    );
    // The QEMU-side socket owner remains alive but loses the backend stream.
    let mut bytes = [0; 4096];
    until(|| match link.read(&mut bytes) {
        Ok(0) => Some(()),
        Ok(_) => None,
        Err(error) if error.kind() == ErrorKind::WouldBlock => None,
        Err(error) => panic!("QEMU stream: {error}"),
    });
    println!("PASS: route event closes existing host flow and QEMU stream");
}

#[test]
fn public_local_zone_admission_and_route_event() {
    let current = std::fs::read_link("/proc/self/ns/net").unwrap();
    if let Some(parent) = std::env::var_os(CHILD) {
        assert_ne!(
            current.as_os_str(),
            parent,
            "must create a new network namespace"
        );
        let mapping = std::fs::read_to_string("/proc/self/uid_map").unwrap();
        let ids: Vec<u32> = mapping
            .split_whitespace()
            .map(|n| n.parse().unwrap())
            .collect();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0], 0);
        assert_ne!(ids[1], 0);
        assert_eq!(ids[2], 1);
        ip(&["link", "set", "lo", "up"]);
        ip(&["addr", "add", "192.0.2.1/32", "dev", "lo"]);
        ip(&["-6", "addr", "add", "2001:db8::1/128", "dev", "lo", "nodad"]);
        ip(&["route", "add", "198.51.100.0/24", "dev", "lo"]);
        ip(&["-6", "route", "add", "2001:db8:1::/64", "dev", "lo"]);
        let mut routes = RouteLookup::new().unwrap();
        for address in ["192.0.2.1", "2001:db8::1"] {
            let destination = address.parse().unwrap();
            assert!(
                !network::filter::lan(destination),
                "fixture must be outside LAN prefixes"
            );
            assert_eq!(
                routes.is_host(destination),
                Ok(true),
                "public RTN_LOCAL {address}"
            );
        }
        for address in ["198.51.100.1", "2001:db8:1::1"] {
            assert_eq!(
                routes.is_host(address.parse().unwrap()),
                Ok(false),
                "nonlocal route {address}"
            );
        }
        matrix("192.0.2.1");
        matrix("2001:db8::1");
        route_event();
    } else {
        let mut child = Command::new("unshare")
            .args(["--user", "--map-root-user", "--net"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env(CHILD, current)
            .spawn()
            .expect("unprivileged user/network namespace is required");
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "namespace regression failed: {status}");
                break;
            }
            if start.elapsed() >= Duration::from_secs(45) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("namespace regression exceeded 45 seconds");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
