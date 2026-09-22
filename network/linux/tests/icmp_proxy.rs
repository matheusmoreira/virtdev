use network::stack::{
    Protocol,
    netstack::{GATEWAY_MAC, IngestOutcome, NetStack},
};
use network_linux::icmp::PingProxy;
use smoltcp::{phy::ChecksumCapabilities, time::Instant, wire::*};
use std::time::{Duration, Instant as Clock};

#[test]
fn real_ping_sockets_preserve_guest_identifiers_sequences_and_payloads() {
    let large_payload: Vec<u8> = (0..1452).map(|n| (n % 251) as u8).collect();
    for destination in [
        IpAddress::Ipv4(Ipv4Address::LOCALHOST),
        IpAddress::Ipv6(Ipv6Address::LOCALHOST),
        IpAddress::Ipv6(Ipv4Address::LOCALHOST.to_ipv6_mapped()),
    ] {
        for payload in [b"controlled echo data".as_slice(), large_payload.as_slice()] {
            let ipv6 = matches!(destination, IpAddress::Ipv6(_));
            let mut proxy = PingProxy::<2>::new().unwrap();
            let mut stack = NetStack::new(Instant::ZERO);
            let caps = ChecksumCapabilities::default();
            let mut frame = [0; 1514];
            let mac = EthernetAddress([2, 0, 0, 0, 0, 2]);
            let header = if let IpAddress::Ipv6(dst) = destination {
                let src = Ipv6Address::new(0xfd00, 0x7664, 0, 0, 0, 0, 0, 2);
                let repr = Icmpv6Repr::EchoRequest {
                    ident: 1234,
                    seq_no: 99,
                    data: payload,
                };
                Ipv6Repr {
                    src_addr: src,
                    dst_addr: dst,
                    next_header: IpProtocol::Icmpv6,
                    payload_len: repr.buffer_len(),
                    hop_limit: 64,
                }
                .emit(&mut Ipv6Packet::new_unchecked(&mut frame[14..]));
                repr.emit(
                    &src,
                    &dst,
                    &mut Icmpv6Packet::new_unchecked(&mut frame[54..54 + repr.buffer_len()]),
                    &caps,
                );
                54
            } else {
                let repr = Icmpv4Repr::EchoRequest {
                    ident: 1234,
                    seq_no: 99,
                    data: payload,
                };
                Ipv4Repr {
                    src_addr: Ipv4Address::new(10, 0, 0, 2),
                    dst_addr: Ipv4Address::LOCALHOST,
                    next_header: IpProtocol::Icmp,
                    payload_len: repr.buffer_len(),
                    hop_limit: 64,
                }
                .emit(&mut Ipv4Packet::new_unchecked(&mut frame[14..]), &caps);
                repr.emit(
                    &mut Icmpv4Packet::new_unchecked(&mut frame[34..34 + repr.buffer_len()]),
                    &caps,
                );
                34
            };
            EthernetRepr {
                src_addr: mac,
                dst_addr: GATEWAY_MAC,
                ethertype: if ipv6 {
                    EthernetProtocol::Ipv6
                } else {
                    EthernetProtocol::Ipv4
                },
            }
            .emit(&mut EthernetFrame::new_unchecked(&mut frame[..]));
            let frame = &frame[..header + 8 + payload.len()];
            assert!(matches!(
                proxy.ingest(Instant::ZERO, frame, |_| false),
                Some(IngestOutcome::Denied(_))
            ));
            assert_eq!(
                proxy.ingest(Instant::ZERO, frame, |key| {
                    assert_eq!(key.protocol, Protocol::Icmp);
                    true
                }),
                Some(IngestOutcome::Queued)
            );
            let start = Clock::now();
            loop {
                assert!(start.elapsed() < Duration::from_secs(1));
                proxy.poll(Instant::ZERO, &mut stack).unwrap();
                if let Some(frame) = stack.outbound() {
                    assert_eq!(EthernetFrame::new_checked(frame).unwrap().dst_addr(), mac);
                    if ipv6 {
                        let ip = Ipv6Packet::new_checked(&frame[14..]).unwrap();
                        assert_eq!(IpAddress::Ipv6(ip.src_addr()), destination);
                        assert_eq!(
                            ip.dst_addr(),
                            "fd00:7664::2".parse::<Ipv6Address>().unwrap()
                        );
                        let icmp = Icmpv6Packet::new_checked(&frame[54..]).unwrap();
                        assert_eq!(
                            Icmpv6Repr::parse(&ip.src_addr(), &ip.dst_addr(), &icmp, &caps)
                                .unwrap(),
                            Icmpv6Repr::EchoReply {
                                ident: 1234,
                                seq_no: 99,
                                data: payload
                            }
                        );
                    } else {
                        let icmp = Icmpv4Packet::new_checked(&frame[34..]).unwrap();
                        assert_eq!(
                            Icmpv4Repr::parse(&icmp, &caps).unwrap(),
                            Icmpv4Repr::EchoReply {
                                ident: 1234,
                                seq_no: 99,
                                data: payload
                            }
                        );
                    }
                    break;
                }
            }
        }
    }
}
