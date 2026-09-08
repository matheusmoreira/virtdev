# Replacement network contract

This file defines the behavior the freestanding Rust backend must preserve
before it can replace passt and the temporary host firewall. The current
launcher remains authoritative until the replacement passes the migration gate
below.

## Finished replacement scope

The finished backend completely replaces passt and the nftables firewall with
per-VM rootless userspace networking. All VM network communications pass through
its admission and protocol handling; no alternate guest network path bypasses
the backend. TCP, UDP, IPv4, IPv6 and DNS over both UDP and TCP are required for
completion, together with address configuration, relevant ICMP/ICMPv6 errors,
MTU handling and host SSH ingress. A partial protocol milestone does not satisfy
the replacement gate.

Packet inspection and monitoring are also required. Observation covers both
directions and denied ingress, preserves datagram/frame boundaries, and reports
capture loss. Monitoring work and storage are bounded per VM; a slow monitor
cannot stall forwarding or widen policy. Encrypted application payloads remain
encrypted; frame and flow metadata remain observable.

## Development status

`network-linux` now connects admitted IPv4/TCP flows to real host sockets using
the sibling, in-development liblinux checkout. It provides a fixed flow pool,
bidirectional forwarding, half-close propagation, deadlines and epoll readiness
through a bounded Unix stream reactor. A freestanding development executable,
`virtdev-net`, listens for one QEMU connection and forwards only explicitly
granted TCP endpoints. Tests exercise the executable, guest TCP stack, real
Unix streams and host TCP together. Complete-frame observation hooks cover
ingress outcomes and sent egress without duplicate events on I/O retries.
Optional nonblocking inspection output exports full frames and capture-loss
counts to a per-VM collector, which displays metadata and saves bounded PCAP.

This is a development runtime milestone. DHCPv4 and IPv6 router advertisements configure the private link. Loopback
host SSH ingress works independently of egress admission. TCP and UDP forward
over IPv4 and IPv6, including bounded UDP fragmentation/reassembly and DNS
UDP/TCP fallback. Kernel-backed zone classification and custom host-port admission are available
in the development executable. External echo and UDP unreachable/MTU error translation are implemented.
Installed zone-file/lifecycle integration remains outstanding. It does not replace the current
launcher or firewall. See `linux/README.md` for the development interface.

## Isolation and policy

- Each VM has its own backend process and bounded state. No flow, DNS, or log
  state is shared between projects.
- Host and inter-project isolation are hard boundaries. Parse errors, resource
  exhaustion, and missing policy deny new traffic rather than widening access.
- Zone selection precedence is explicit `--zone`, then the host-controlled
  project `zone` file, then `none`. An absent or invalid file selects `none`.
- The public meanings of `none`, `wan`, `lan`, `full`, and custom host-port
  zones remain unchanged. Host-to-guest SSH replies remain available in every
  zone; they do not authorize guest-initiated host access.
- A denied TCP flow is silently dropped. The backend does not synthesize a RST
  that could disclose policy or destination state.

Flow admission is keyed by protocol and source/destination address family,
address and port. Retransmitted SYNs are idempotent for that key. UDP admission waits for a complete checksum-validated datagram; incomplete
fragment assemblies never open host sockets.

## DNS authority

The install-time guest resolver is independent from backend DHCP or DNS
observation. Per-domain egress policy is future work: no domain rule is part of
the current CLI or configuration contract, and no precedence relative to zones
is implied yet.

## Transport and lifecycle

- QEMU carries one four-byte-length-prefixed Ethernet frame at a time, capped
  at 1514 bytes. The launcher advertises MTU 1500 and disables checksum,
  segmentation, UDP/tunnel, and dynamic guest offloads in both directions.
  Incomplete reads and writes never publish or discard a partial frame.
- Backend readiness is proven before the SSH port or launch success is
  published.
- If a ready backend later dies, the VM continues running offline. Network
  state is fail-closed, status must expose the degraded condition, and recovery
  requires a bounded backend or VM restart. Backend death never widens policy.
- Shutdown and cleanup remain per-VM and must not delete controls owned by an
  indeterminate or live process.

## Migration gate

The Rust backend becomes the default only after the canonical gate covers the
finished replacement scope above, zone
semantics, full flow identity, bounded parser and resource failure, stream
short-I/O, exact QEMU feature arguments, readiness, backend death, cleanup, and
packaged execution. The temporary firewall stays untouched until that behavior
is implemented and verified; removal is a separate migration.
