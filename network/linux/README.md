# Linux network backend

`network-linux` is the `no_std`, allocation-free host transport for the
replacement backend. It uses `network` for the guest packet stack and
`liblinux` for socket and epoll system calls. The local `io.rs` adapter calls
`getsockname` and `sendmsg` through liblinux's raw syscall macro because the
dependency has no wrappers for those calls. It has a freestanding executable
and a bounded QEMU Unix stream reactor. `make install`
installs it with the supervisor used by every VM launch path. Make uses `jq`
to select the executable reported by Cargo, including when a configured target
triple changes its output path.

The Cargo path dependency expects `liblinux` beside the virtdev checkout:

```text
~/virtdev/network/linux/Cargo.toml
~/liblinux/Cargo.toml
```

Edits to that liblinux checkout are used on the next build. The path dependency
is intentional during development; its source is not pinned by Cargo.lock.
Registry dependencies still come from `network/vendor`, offline. See
`../SUPPLY-CHAIN.md` for the dependency status.

From the virtdev root, run:

```sh
CARGO_BUILD_JOBS=1 cargo build --manifest-path network/Cargo.toml --workspace --features runtime --locked --offline
CARGO_BUILD_JOBS=1 cargo test --manifest-path network/Cargo.toml --workspace --features runtime --locked --offline -- --test-threads=1
cargo fmt --manifest-path network/Cargo.toml -p network -p network-linux -- --check
```

The package list in the formatting check keeps it within this repository;
`cargo fmt --all` also traverses the external liblinux checkout.
With `runtime`, omit `--all-targets`: it overrides the freestanding binary's
`test = false` and tries to link the standard test harness into its entry point.
Integration tests launch the real executable as a child process instead.

## Development executable

`network/target/debug/virtdev-net` is a static Linux executable with no libc,
allocator or standard library. Its entry point supports x86_64 and aarch64;
execution has been verified on x86_64. The `runtime` feature opts into building
it. Both ordinary and release builds abort on panic.

Create a private directory for each run and supply an absolute socket path:

```sh
runtime_dir=$(mktemp -d)
network/target/debug/virtdev-net --socket="$runtime_dir/network.sock" \
    --allow-tcp=127.0.0.1:8080
```

This grants one exact development destination; without `--allow-tcp` it denies
all new TCP connections. `--allow-udp=address:port` independently grants UDP;
IPv6 endpoints use `[address]:port` for either protocol. These are development
grants; installed launches use zones. The local DHCPv4 service offers
`10.0.0.2/24`, gateway `10.0.0.1`,
MTU 1500 and a one-hour lease. Static configuration also works. Connect QEMU
using `-netdev stream,id=net0,server=off,addr.type=unix,addr.path=...`. Preserve
the complete virtio MTU/offload arguments from `lib/virtdev/qemu`.

The process reserves 16 flows with 4096 bytes in each TCP direction (128 KiB),
plus socket/frame state and separate kernel socket buffers. It waits at most
30 seconds for its first QEMU connection, closes the listener once connected,
and exits on EOF, malformed framing or fatal reactor errors. Normal Linux
SIGTERM terminates the process and closes its descriptors. It never reconnects
or shares a previous VM's flow state. The installed supervisor receives
`listening` and `connected` over a
private inherited `--ready-fd` pipe. It records PID/start ticks in `network.state`
and verifies those before SSH-port publication. The supervisor is systemd's
main process; QEMU and the backend remain in the same unit. `qemu.state` binds
QEMU's PID/start identity to the supervisor's, which `virtdev pid` verifies
before returning the child PID. Backend death keeps QEMU running offline.
Host link/address/route changes also take the backend offline, conservatively
revoking existing admissions; restart the VM to recover.

Binding never unlinks an existing path. After this process and its QEMU peer
have exited, the owner of the private directory can remove it. The backend
does not delete pathname controls whose ownership could have changed.

## Guest configuration and host SSH

DHCPv4 is local to the private link in every admission policy. It never opens a
host UDP socket. The single lease tracks client MAC and optional client ID,
renews at 30 minutes, expires after an hour, and supports release and a bounded
10-second decline hold. Requests for another address receive a NAK; relays,
malformed or ambiguous options and exchanges with other servers are ignored.
Replies share the existing output frame slot and packet observation. No DNS
server is advertised: installed guests retain their install-time resolver.

`--ssh-port=2222` binds `127.0.0.1:2222` and forwards to `10.0.0.2:22`.
`--ssh-port=0` reserves a kernel-assigned port and reports `ssh-port=N` on stderr.
Binding preserves existing listeners. One TCP slot is reserved from guest egress
while SSH is enabled; host ingress shares the bounded TCP pool and the same
interface, deadlines, backpressure and half-close handling. Replies require the
complete accepted flow identity and grant no guest-initiated host permission.
Diagnostic port output is separate from the inherited readiness pipe.

Virtdev's shared SSH transport sets `ServerAliveInterval=60` and
`ServerAliveCountMax=3` for interactive, batch and readiness-probe connections.
The encrypted SSH keepalives forward application data, preserving healthy
quiet sessions across the shared 300-second TCP idle timeout. Clients connecting
directly to the forwarded port must supply their own keepalive policy.

## Echo and network errors

External ICMP/ICMPv6 echo requests use Linux's unprivileged datagram ping sockets
under the same zone admission. A fixed pool tracks eight pending sequences per
flow, each expiring ten seconds after its most recent accepted request. Replies
preserve the guest identifier, sequence and payload; incoming host identifiers
never become guest-visible flow identity. IPv4-mapped IPv6 echo destinations
use IPv4 ICMP on the host socket and return ICMPv6 replies with the mapped
destination as their source and a recomputed checksum.
The host's `ping_group_range` controls availability. Echoes to the local gateway
stay local. Fragmented external echo requests are currently unsupported.

UDP refusal/unreachable errors produce bounded ICMP errors quoting the original
addresses, ports and transport header. An `EMSGSIZE` send/receive failure uses
the kernel socket's MTU for fragmentation-needed or packet-too-big messages.
Denied flows receive no such destination-state disclosure. TCP uses its stream
error/close handling and the guest interface's MSS/MTU negotiation.

## Zone admission

`--zone=none|wan|lan|full` selects the corresponding zone; it is mutually
exclusive with development endpoint grants. Repeated `--host-port=8080:tcp`
or `--host-port=5353:udp` options represent a custom zone's host holes on that
base. The pool allows at most 128 protocol/port entries (64 dual-protocol lines).
Unknown zones, invalid ports and mixed zone/development grants fail startup.

Classification preserves the public zone policy's LAN prefix sets and asks Linux
for the selected destination route's `RTN_LOCAL` classification. Publicly
numbered host addresses therefore remain host destinations. Lookup failure
fails closed. The existing built-in host-loopback map remains disabled; custom
host holes enable it with their base policy. Guest gateway addresses map to
host loopback, and IPv4-mapped IPv6 addresses receive IPv4 classification.

The backend subscribes to host link/address/route changes before admission. A
change closes the session and requires a restart, so existing admitted flows
cannot keep access under changed host routing. The QEMU guest remains offline.
This conservative restart behavior also applies to unrelated host link events.
The installed launcher resolves project defaults and custom files through
`lib/virtdev/network`, then the supervisor passes a complete policy to the backend.

## IPv6 and datagrams

The private IPv6 prefix is `fd00:7664::/64`, gateway `fe80::1`. Valid router
solicitations activate prefix/MTU advertisements; subsequent advertisements
renew the route every 200 seconds. TCP uses the same AnyIP interface, NDP and
bounded flow pool as IPv4. Interface addresses and source validation include
the private prefix and guest link-local addresses.

The executable enables a separate fixed pool of 16 connected UDP peers. Each
flow is keyed by protocol, address family and both complete endpoints. Kernel
peer matching rejects replies from another source address/port. UDP expires
after 60 idle seconds. A TCP grant does not authorize UDP. DNS uses ordinary
zone-governed UDP/TCP transport, including truncated-UDP retry over TCP; no DNS
proxy or unconditional DNS exception is present.

One 65,535-byte assembly and one 65,535-byte reply buffer are reserved per VM.
Out-of-order IP fragments assemble for at most 30 seconds. Overlaps abort the
assembly; competing fragmented identities drop while the slot is occupied.
Guest IPv4 DF and unfragmented IPv6 datagrams forbid host fragmentation and
receive a path-MTU error when needed. Reassembled datagrams may fragment on
smaller host paths. Host replies are fragmented to the 1500-byte guest MTU,
including IPv6 fragment headers. Empty datagrams stay empty, and oversized kernel receives are rejected
as whole datagrams. Host UDP sends make one nonblocking atomic attempt; a
congested socket loses the complete datagram and increments the drop counter.
An unread QEMU stream suppresses UDP receive interests while expiry continues.
IPv4 options and IPv6 extension chains other than the UDP fragment header are
currently rejected.

## Driving the reactor

`Reactor::drive` performs at most 64 work rounds before yielding to reread the
clock. It retains a decoded frame while the proxy reports `Occupied`, and
retains the proxy's outbound frame and write offset across short writes.
A vectored `sendmsg` submits the remaining length prefix and payload together;
the retained cursor counts accepted bytes across both parts.
After `Idle`, wait on the reactor with the proxy's next deadline. Stack transmit
timers and QEMU read interest are suppressed while output is blocked; host flow
expiry still runs. EOF closes the whole per-VM session instead of reconnecting.

An `Observer` receives complete Ethernet frames with their monotonic timestamp
and either the ingress result or an egress marker. Ingress is observed after
ingest returns successfully (including denial); egress after all framed bytes
reach the Unix socket. `Queued` does not mean host delivery. Observers must use
bounded, nonblocking work and report any capture loss; `()` disables observation.

## Packet inspection

Start a collector before the backend, using a new socket inside the same private
per-VM directory:

```sh
python3 -B network/tools/inspect_packets.py --socket="$runtime_dir/inspection.sock" \
    --pcap="$runtime_dir/capture.pcap" &
# Wait for the collector's "inspection listening" diagnostic before launching:
network/target/debug/virtdev-net --socket="$runtime_dir/network.sock" \
    --allow-tcp=127.0.0.1:8080 --inspect="$runtime_dir/inspection.sock"
```

The collector shows direction, ingress disposition, length, TCP/UDP endpoints
and cumulative capture drops. It also handles IPv6 headers in captured frames;
TCP and UDP forwarding support both IP versions. Full Ethernet frames are available
in PCAP for Wireshark or tcpdump, including encrypted payload bytes. The simple
summary leaves IPv6 extension headers opaque. It does not interpret encrypted
traffic, reassemble application streams or apply DNS/domain policy.

`--pcap` exclusively creates a private file, capped by `--max-bytes` (default
16 MiB). At the cap the collector continues displaying records without growing
the file. `--max-packets=N` stops after N records. Classic PCAP stores frames;
direction, disposition and capture-loss counts are shown on stdout. PCAP time
is converted from backend monotonic time using the collector's startup wall
clock offset, so both processes must share the host time namespace. PCAP layout
follows the [capture file format specification](https://www.ietf.org/archive/id/draft-gharris-opsawg-pcap-02.html).

The backend sends one nonblocking Unix datagram per observation with no retry
queue. A full or disconnected receiver increments capture loss without changing
forwarding or admission. An explicitly configured receiver must exist when the
backend starts. Recovery uses a new backend/collector session; the backend never
reconnects to a replacement pathname. Both processes leave socket cleanup to
the private directory's owner. `Monitor::counters()` also exposes per-direction
frame/byte counts, denied ingress, invalid source/destination and capture drops.
These count observations, not host delivery or every possible parser rejection.

The development inspection record is little endian and versioned by its magic:

| Offset | Type | Meaning |
| --- | --- | --- |
| 0 | 4 bytes | `VDN1` |
| 4 | u64 | Sequence, starting at 1, including lost records |
| 12 | u64 | Monotonic microseconds |
| 20 | u64 | Capture drops preceding this record |
| 28 | u8 | 0 from guest, 1 to guest |
| 29 | u8 | 0 queued/sent, 1 denied, 2 invalid destination, 3 invalid source |
| 30 | u16 | Ethernet frame length, at most 1514 |
| 32 | bytes | Complete Ethernet frame |

All counters saturate. Ingress denial can include policy, resource exhaustion
or synchronous host connection failure. `Queued` only means stack ingestion.

## Driving the proxy

`TcpProxy<FLOWS>` borrows an empty array of `SocketStorage` and an array of
`TcpBuffers<SIZE>`. This reserves `FLOWS * SIZE * 2` bytes for guest TCP data,
plus socket state and fixed packet buffers. Each admitted connection owns one
kernel TCP socket, whose kernel buffers are additional memory. The pool never
grows and no userspace allocator is required.

The transport driver supplies monotonic smoltcp `Instant` values and follows
these steps:

1. Decode a QEMU stream frame with `FrameDecoder`, then pass the Ethernet
   payload to `ingest(now, frame, admit)`. The admission callback receives the
   validated complete TCP flow key. It must obtain its decision from host
   policy; the library does not classify zones. Returning false silently drops
   the new SYN. Existing flows retain their original decision.
2. Consume the decoded frame after a successful ingest, including a denied or
   invalid-source/destination result. On `LoadError::Occupied`, retain it until
   the pending outbound frame has been sent. No admission side effects occur
   on this retry path.
3. Call `poll(now)` after ingestion, host readiness, a stack/flow deadline, or
   releasing an outbound frame. It makes at most one nonblocking attempt per
   direction per connected flow, using cached host readiness to avoid polling
   inactive sockets. Partial sends consume only accepted bytes. Receive
   capacity limits host reads, so guest TCP windows apply backpressure.
4. Send `outbound()` with `PendingFrameWrite`. Retain the frame and cursor
   across partial writes and call `clear_outbound()` only after the complete
   prefix and payload have been sent.
5. Before sleeping, watch QEMU readiness and the proxy's borrowed
   `readiness_descriptor()` for readability. Use `poll_at(now)` as the earliest
   timer deadline. Host interests follow available guest buffer capacity, so
   idle writable sockets do not keep waking the driver.

Retransmitted SYNs reuse the same host connection. Distinct source addresses or
ports remain independent even when they target the same destination. A full
pool or synchronous connection failure drops the new SYN. Asynchronous
connection errors reset and reclaim the admitted flow; other flows continue.
Guest resets also reclaim listeners left in smoltcp's `Listen` state during a
partial handshake.

A FIN is forwarded only after preceding data has been consumed in that
direction. The opposite direction remains open. Both guest and host handshakes
must complete within the connect timeout (default 30 seconds), and flows with
no forwarded data or close progress expire after the idle timeout (default
300 seconds). Dropping the proxy closes its host descriptors.

## Verification

The tests run without a VM or firewall changes. They connect an in-memory
smoltcp guest interface to the proxy and use real Linux loopback TCP on the
host side. They cover transfers larger than the proxy buffers, concurrent
connections to one destination, FIN in both orders, handshake reset cleanup,
denied SYNs, repeated SYNs, pool exhaustion, deadline cleanup and slot reuse.
The syscall tests also cover refused connections and descriptor cleanup.

The stream tests cover every split of an ARP frame, coalesced frames, real
kernel backpressure with three-byte reads, malformed lengths, truncated EOF,
path collision preservation and idle waits. Executable tests forward 8 KiB in
both directions through split Unix stream I/O and half-closes, and verify
default denial and shutdown on malformed input.

Inspection tests fill/disconnect a real datagram receiver and prove TCP
forwarding completes while the collector is stalled. The Python collector tests
verify record rejection, complete PCAP frames, the file size cap and preservation
of existing capture files/symlinks. Run them with
`python3 -B -m unittest discover -s network/tools -p 'test_*.py'`.

The shell suite checks rootless zone configuration, supervisor ownership,
backend death, port publication, and bounded cleanup. When a user systemd
manager is available, it also verifies actual unit/QMP readiness and offline
status. The optional VM gate boots the installed host kernel and real OpenSSH,
curl and pacman inside a disposable initramfs:

```sh
unshare --user --map-root-user --net python3 -B network/tools/vm_smoke.py \
  --output /absolute/private/scratch --prefix /absolute/package-stage/usr
```

Add `--ssh-idle-seconds 310` to verify that an authenticated command stays
connected while quiet beyond the backend's 300-second TCP idle timeout, using
the installed shared SSH transport. The option accepts 0–600 seconds and
defaults to 0. The guest verification deadline grows with the requested wait.
Run again with `python3 -OB` to exercise the optimized interpreter. The
harness verifies a packet from its controlled TCP connection in the PCAP.
It launches netexec directly in the private network namespace without the
SSH proxy. The SSH transport suite tests socket handoff with a local sshd
and a simulated manager. The separate systemd test runs a real user service
with a test peer. Live VM acceptance is covered in [Migration](../../MIGRATION.md).

Allow space for a 512 MiB guest plus QEMU and archive construction. Use one
vCPU. The fixture requires matching installed kernel/virtio modules, KVM, C
compiler, zstd, iproute2, OpenSSH, curl and pacman. Its DNS/HTTP servers and link
configuration exist only in the new network namespace. It downloads an inert
synthetic package from the controlled server, with unsigned fixture verification
explicitly disabled in that guest only. Generated keys/captures stay in the
chosen scratch directory. No host firewall or routes are changed.
