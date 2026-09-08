# Linux TCP forwarding development

`network-linux` is the `no_std`, allocation-free host transport for the
replacement backend. It uses `network` for the guest packet stack and
`liblinux` for socket and epoll system calls. It is currently a library, with
no installed executable or launcher integration.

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
CARGO_BUILD_JOBS=1 cargo build --manifest-path network/Cargo.toml --workspace --locked --offline
CARGO_BUILD_JOBS=1 cargo test --manifest-path network/Cargo.toml --workspace --all-targets --locked --offline -- --test-threads=1
cargo fmt --manifest-path network/Cargo.toml -p network -p network-linux -- --check
```

The package list in the formatting check keeps it within this repository;
`cargo fmt --all` also traverses the external liblinux checkout.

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
   releasing an outbound frame. It makes one nonblocking attempt per direction
   per connected flow. Partial sends consume only accepted bytes. Receive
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

## What is verified and what comes next

The tests run without a VM or firewall changes. They connect an in-memory
smoltcp guest interface to the proxy and use real Linux loopback TCP on the
host side. They cover transfers larger than the proxy buffers, concurrent
connections to one destination, FIN in both orders, handshake reset cleanup,
denied SYNs, repeated SYNs, pool exhaustion, deadline cleanup and slot reuse.
The syscall tests also cover refused connections and descriptor cleanup.

The next integration is the QEMU Unix stream reactor and freestanding entry
point. Zone policy, host-to-guest SSH/port forwarding, DHCP/DNS, UDP/IPv6,
launcher readiness and backend lifetime still need implementation. Dependency
pinning and the migration checks in `../CONTRACT.md` remain for deployment.
