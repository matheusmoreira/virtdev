# Replacement network contract

This file defines the behavior the freestanding Rust backend must preserve
for the rootless backend used by project, maintenance and installer VMs.
The implementation replaces passt and host nftables rules with per-VM admission.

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

## Implementation status

The static `virtdev-net` executable is `no_std` and allocation free, using
liblinux for host syscalls and a shared smoltcp interface for guest TCP/control
traffic. Fixed pools forward IPv4/IPv6 TCP, UDP and echo. DHCPv4 and IPv6
router advertisements configure the link. UDP supports bounded fragment
reassembly/reply fragmentation and ICMP unreachable/MTU errors. DNS uses the
ordinary UDP/TCP policy, including truncated-response TCP fallback.

`virtdev-netexec` supervises the backend and QEMU through inherited-pipe
readiness. Project and maintenance launches require live backend proof before
publishing SSH readiness. Installer cleanup also requires child-reaping proof.
`virtdev status` and `virtdev list` expose `running-offline` after backend death.
Packet inspection is available through `virtdev inspect` and launch `--inspect`.
See `linux/README.md` for resource bounds, supported packet forms and limitations.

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
address and port. Retransmitted SYNs are idempotent for that key. UDP admission
waits for a complete checksum-validated datagram; incomplete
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

The canonical gate covers the finished replacement scope above, zone
semantics, full flow identity, bounded parser and resource failure, stream
short-I/O, exact QEMU feature arguments, readiness, backend death, cleanup, and
packaged execution. Rust tests, shell lifecycle checks, real systemd/QMP checks
and the disposable VM smoke cover these boundaries. `network/tools/vm_smoke.py`
boots a real kernel with DHCP/SLAAC, strict SSH, fragmented UDP, an IPv6-only
resolver with TCP fallback, and an IPv6 HTTP package download/pacman install.
Run it against an installed staging prefix before a release. It requires KVM
and an unprivileged user/network namespace; it changes only that namespace.
