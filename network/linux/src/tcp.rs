//! Fixed-capacity guest TCP to host TCP forwarding.
//!
//! The caller supplies admission policy, packet transport, monotonic time and
//! all TCP buffers. No heap or background thread is used. Each poll attempts at
//! most one send and one receive per connected flow, preserving backpressure.

use linux::definitions::{EPOLLERR, EPOLLHUP, EPOLLIN, EPOLLOUT};
use network::stack::netstack::{GATEWAY_IP, GUEST_IP, IngestOutcome, NetStack};
use network::stack::{FlowKey, LoadError};
use smoltcp::iface::{SocketHandle, SocketSet, SocketStorage};
use smoltcp::socket::tcp;
use smoltcp::time::{Duration, Instant};

use crate::io::{Errno, Event, FileDescriptor, Poller, TcpListener, TcpSocket};

/// Caller-owned storage for the two directions of one guest TCP connection.
pub struct TcpBuffers<const SIZE: usize> {
    rx: [u8; SIZE],
    tx: [u8; SIZE],
}

impl<const SIZE: usize> TcpBuffers<SIZE> {
    pub const fn new() -> Self {
        Self {
            rx: [0; SIZE],
            tx: [0; SIZE],
        }
    }
}

impl<const SIZE: usize> Default for TcpBuffers<SIZE> {
    fn default() -> Self {
        Self::new()
    }
}

/// Deadlines for completing both handshakes and for a flow making no progress.
#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    pub connect: Duration,
    pub idle: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(30),
            idle: Duration::from_secs(300),
        }
    }
}

struct Flow {
    key: FlowKey,
    host: TcpSocket,
    deadline: Instant,
    interest: u32,
    readable: bool,
    writable: bool,
    bound: bool,
    established: bool,
    read_eof: bool,
    write_closed: bool,
}

struct Slot {
    guest: SocketHandle,
    flow: Option<Flow>,
}

/// One guest interface and a fixed pool of independent IPv4/IPv6 TCP flows.
pub struct TcpProxy<'a, const FLOWS: usize> {
    stack: NetStack,
    sockets: SocketSet<'a>,
    slots: [Slot; FLOWS],
    poller: Poller,
    timeouts: Timeouts,
    ssh: Option<TcpListener>,
    ssh_port: u16,
    udp: Option<&'a mut crate::udp::UdpProxy<FLOWS>>,
    protocol_turn: u8,
    ping: Option<&'a mut crate::icmp::PingProxy<FLOWS>>,
}

impl<'a, const FLOWS: usize> TcpProxy<'a, FLOWS> {
    /// Reserve every socket and byte buffer up front. Empty pools/buffers and
    /// zero timeouts are rejected. The supplied SocketStorage must be empty.
    pub fn new<const SIZE: usize>(
        now: Instant,
        storage: &'a mut [SocketStorage<'a>; FLOWS],
        buffers: &'a mut [TcpBuffers<SIZE>; FLOWS],
        timeouts: Timeouts,
    ) -> Result<Self, Errno> {
        if FLOWS == 0
            || SIZE == 0
            || timeouts.connect.total_millis() == 0
            || timeouts.idle.total_millis() == 0
        {
            return Err(Errno::EINVAL);
        }
        let poller = Poller::new()?;
        let mut sockets = SocketSet::new(&mut storage[..]);
        if sockets.iter().next().is_some() {
            return Err(Errno::EINVAL);
        }
        let mut buffers = buffers.iter_mut();
        let slots = core::array::from_fn(|_| {
            let buffers = buffers.next().expect("one buffer pair per slot");
            let socket = tcp::Socket::new(
                tcp::SocketBuffer::new(&mut buffers.rx[..]),
                tcp::SocketBuffer::new(&mut buffers.tx[..]),
            );
            Slot {
                guest: sockets.add(socket),
                flow: None,
            }
        });
        Ok(Self {
            stack: NetStack::new(now),
            sockets,
            slots,
            poller,
            timeouts,
            ssh: None,
            ssh_port: 49152,
            udp: None,
            protocol_turn: 0,
            ping: None,
        })
    }

    pub fn enable_udp(&mut self, udp: &'a mut crate::udp::UdpProxy<FLOWS>) -> Result<(), Errno> {
        if self.udp.is_some() {
            return Err(Errno::EINVAL);
        }
        self.poller
            .add(udp.descriptor(), FLOWS as u64 + 1, EPOLLIN)?;
        self.udp = Some(udp);
        Ok(())
    }

    pub fn enable_ping(
        &mut self,
        ping: &'a mut crate::icmp::PingProxy<FLOWS>,
    ) -> Result<(), Errno> {
        if self.ping.is_some() {
            return Err(Errno::EINVAL);
        }
        self.poller
            .add(ping.descriptor(), FLOWS as u64 + 3, EPOLLIN)?;
        self.ping = Some(ping);
        Ok(())
    }

    /// Enable loopback host ingress to the fixed guest SSH address. One TCP
    /// slot is reserved from egress admission while this listener is enabled.
    pub fn listen_ssh(&mut self, port: u16) -> Result<u16, Errno> {
        if self.ssh.is_some() {
            return Err(Errno::EINVAL);
        }
        let listener = TcpListener::bind_loopback(port)?;
        let port = listener.port()?;
        self.poller
            .add(listener.descriptor(), FLOWS as u64, EPOLLIN)?;
        self.ssh = Some(listener);
        Ok(port)
    }

    /// Inspect, admit and process a decoded Ethernet frame. Policy is consulted
    /// once per complete flow key; retransmitted SYNs reuse the connection.
    /// A denial, full pool or synchronous host connect error silently drops the SYN.
    /// Existing flows retain their admission decision until they are reclaimed.
    ///
    /// Occupied means the transport must retain this frame and finish sending
    /// outbound first. Processing each admitted SYN before the next admission
    /// binds its smoltcp listener to the correct source, even at a shared target.
    pub fn ingest(
        &mut self,
        now: Instant,
        frame: &[u8],
        mut admit: impl FnMut(&FlowKey) -> bool,
    ) -> Result<IngestOutcome, LoadError> {
        if self.stack.outbound().is_some() {
            return Err(LoadError::Occupied);
        }
        if let Some(udp) = &mut self.udp {
            if let Some(outcome) = udp.ingest(now, frame, &mut admit) {
                return Ok(outcome);
            }
        }
        if let Some(ping) = &mut self.ping {
            if let Some(outcome) = ping.ingest(now, frame, &mut admit) {
                return Ok(outcome);
            }
        }
        let result = self.stack.ingest(now, frame, |key| {
            if self
                .slots
                .iter()
                .any(|slot| slot.flow.as_ref().is_some_and(|f| f.key == *key))
            {
                return true;
            }
            if !admit(key) {
                return false;
            }
            if self.ssh.is_some() && self.slots.iter().filter(|s| s.flow.is_none()).count() <= 1 {
                return false;
            }
            let Some((index, slot)) = self
                .slots
                .iter_mut()
                .enumerate()
                .find(|(_, s)| s.flow.is_none())
            else {
                return false;
            };
            let guest = self.sockets.get_mut::<tcp::Socket>(slot.guest);
            if guest.listen((key.dst_addr, key.dst_port)).is_err() {
                return false;
            }
            let host = match TcpSocket::connect_ip(
                network::filter::host_destination(key.dst_addr),
                key.dst_port,
            ) {
                Ok(host) => host,
                Err(_) => {
                    guest.abort();
                    return false;
                }
            };
            let interest = if host.is_connected() { 0 } else { EPOLLOUT };
            if interest != 0
                && self
                    .poller
                    .add(host.descriptor(), index as u64, interest)
                    .is_err()
            {
                guest.abort();
                return false;
            }
            slot.flow = Some(Flow {
                key: *key,
                host,
                deadline: now + self.timeouts.connect,
                interest,
                readable: false,
                writable: true,
                bound: false,
                established: false,
                read_eof: false,
                write_closed: false,
            });
            true
        })?;
        self.stack.poll(now, &mut self.sockets);
        self.observe_guest_states();
        Ok(result)
    }

    /// Frame retained until its complete prefix and payload reach QEMU.
    pub fn outbound(&self) -> Option<&[u8]> {
        self.stack.outbound()
    }

    pub fn clear_outbound(&mut self) {
        self.stack.clear_outbound();
    }

    pub fn len(&self) -> usize {
        self.slots.iter().filter(|slot| slot.flow.is_some()).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Watch this borrowed descriptor for readability alongside the QEMU stream.
    /// A readable epoll descriptor means at least one host socket can progress.
    pub fn readiness_descriptor(&self) -> FileDescriptor {
        self.poller.descriptor()
    }

    pub fn watch_policy_changes(&self, descriptor: FileDescriptor) -> Result<(), Errno> {
        self.poller.add(descriptor, FLOWS as u64 + 2, EPOLLIN)
    }

    /// Combine this deadline with host and QEMU readiness in the outer reactor.
    pub fn poll_at(&mut self, now: Instant) -> Option<Instant> {
        // Stack output cannot progress until the reactor releases its frame.
        // An already-due transmit timer must not spin on a blocked QEMU socket.
        // Flow expiry continues to run even when QEMU has stopped reading.
        let stack_deadline = if self.stack.outbound().is_none() {
            self.stack.poll_at(now, &self.sockets)
        } else {
            None
        };
        self.slots
            .iter()
            .filter_map(|s| s.flow.as_ref().map(|f| f.deadline))
            .chain(stack_deadline)
            .chain(self.udp.as_ref().and_then(|udp| udp.deadline()))
            .chain(self.ping.as_ref().and_then(|ping| ping.deadline()))
            .min()
    }

    /// Drive one bounded round of stack and host I/O without blocking. Fatal
    /// epoll failures are returned; per-connection errors reset and reclaim only
    /// that connection. Call again on readiness, a new guest frame or poll_at.
    pub fn poll(&mut self, now: Instant) -> Result<(), Errno> {
        self.protocol_turn = (self.protocol_turn + 1) % 3;
        if self.protocol_turn == 1 {
            if let Some(ping) = &mut self.ping {
                ping.poll(now, &mut self.stack)?;
            }
        }
        if self.protocol_turn == 2 {
            if let Some(udp) = &mut self.udp {
                udp.poll(now, &mut self.stack)?;
            }
        }
        self.stack.poll(now, &mut self.sockets);
        self.observe_guest_states();
        let mut events = [const { Event { events: 0, data: 0 } }; FLOWS];
        let count = match self.poller.wait(&mut events, 0) {
            Ok(count) => count,
            Err(Errno::EINTR) => 0,
            Err(error) => return Err(error),
        };
        // Consume host-connect events before accepting into any vacant slot.
        let ssh_ready = events[..count]
            .iter()
            .any(|event| event.data == FLOWS as u64);
        for event in &events[..count] {
            if event.data >= FLOWS as u64 {
                continue;
            }
            let slot = &mut self.slots[event.data as usize];
            if let Some(flow) = &mut slot.flow {
                flow.readable |= event.events & (EPOLLIN | EPOLLERR | EPOLLHUP) != 0;
                flow.writable |= event.events & (EPOLLOUT | EPOLLERR | EPOLLHUP) != 0;
                if !flow.host.is_connected() && event.events & (EPOLLOUT | EPOLLERR | EPOLLHUP) != 0
                {
                    match flow.host.finish_connect() {
                        Ok(()) | Err(Errno::EINTR) => {}
                        Err(_) => {
                            self.sockets.get_mut::<tcp::Socket>(slot.guest).abort();
                            slot.flow = None;
                        }
                    }
                }
            }
        }
        if ssh_ready {
            self.accept_ssh(now)?;
        }
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let Some(flow) = &mut slot.flow else { continue };
            let guest = self.sockets.get_mut::<tcp::Socket>(slot.guest);
            if now >= flow.deadline
                || guest.state() == tcp::State::Closed
                || flow.pump(guest, now, self.timeouts.idle).is_err()
            {
                guest.abort();
                slot.flow = None;
                continue;
            }
            flow.update_interest(guest, &self.poller, index as u64)?;
        }
        self.stack.poll(now, &mut self.sockets);
        self.observe_guest_states();
        if let Some(ping) = &mut self.ping {
            ping.poll(now, &mut self.stack)?;
        }
        if let Some(udp) = &mut self.udp {
            udp.poll(now, &mut self.stack)?;
        }
        Ok(())
    }

    fn accept_ssh(&mut self, now: Instant) -> Result<(), Errno> {
        let Some(listener) = &self.ssh else {
            return Ok(());
        };
        let host = match listener.accept() {
            Ok(host) => host,
            Err(Errno::EAGAIN | Errno::EINTR | Errno::ECONNABORTED) => return Ok(()),
            Err(error) => return Err(error),
        };
        // Accept at most one connection per poll, dropping it if full. No
        // unbounded user queue or readable-listener busy loop on exhaustion.
        // Skip ports still occupied after the counter wraps.
        for _ in 0..=FLOWS {
            if !self.slots.iter().any(|slot| {
                slot.flow.as_ref().is_some_and(|f| {
                    f.key.dst_addr == GATEWAY_IP.into() && f.key.dst_port == self.ssh_port
                })
            }) {
                break;
            }
            self.ssh_port = self.ssh_port.checked_add(1).unwrap_or(49152);
        }
        let Some(slot) = self.slots.iter_mut().find(|s| s.flow.is_none()) else {
            return Ok(());
        };
        let guest = self.sockets.get_mut::<tcp::Socket>(slot.guest);
        // A fresh local port per accepted connection prevents a delayed segment
        // from an earlier incarnation matching a reused socket slot.
        let port = self.ssh_port;
        self.ssh_port = self.ssh_port.checked_add(1).unwrap_or(49152);
        self.stack
            .connect_tcp(guest, (GUEST_IP, 22).into(), (GATEWAY_IP, port).into())
            .map_err(|_| Errno::EIO)?;
        slot.flow = Some(Flow {
            key: FlowKey {
                protocol: network::stack::Protocol::Tcp,
                src_addr: GUEST_IP.into(),
                src_port: 22,
                dst_addr: GATEWAY_IP.into(),
                dst_port: port,
            },
            host,
            deadline: now + self.timeouts.connect,
            interest: 0,
            readable: false,
            writable: true,
            bound: true,
            established: false,
            read_eof: false,
            write_closed: false,
        });
        Ok(())
    }

    fn observe_guest_states(&mut self) {
        for slot in &mut self.slots {
            let Some(flow) = &mut slot.flow else { continue };
            let guest = self.sockets.get_mut::<tcp::Socket>(slot.guest);
            // A reset during the guest handshake puts smoltcp back in Listen.
            // That listener must not accept a different source into the old flow.
            let wrong_peer = guest.remote_endpoint().is_some_and(|remote| {
                remote.addr != flow.key.src_addr
                    || remote.port != flow.key.src_port
                    || guest.local_endpoint().is_none_or(|local| {
                        local.addr != flow.key.dst_addr || local.port != flow.key.dst_port
                    })
            });
            if wrong_peer
                || guest.state() == tcp::State::Closed
                || (flow.bound && guest.is_listening())
            {
                guest.abort();
                slot.flow = None;
            } else if guest.remote_endpoint().is_some() {
                flow.bound = true;
            }
        }
    }
}

impl Flow {
    fn pump(
        &mut self,
        guest: &mut tcp::Socket<'_>,
        now: Instant,
        idle: Duration,
    ) -> Result<(), Errno> {
        if !self.host.is_connected() {
            return Ok(());
        }
        if !self.established {
            if !matches!(
                guest.state(),
                tcp::State::Established | tcp::State::CloseWait
            ) {
                return Ok(());
            }
            self.established = true;
            self.deadline = now + idle;
        }

        // A new guest payload gets one optimistic send. After EAGAIN, only
        // host writability permits retry; success retains the readiness hint.
        if !self.write_closed && self.writable && guest.can_recv() {
            let sent = guest
                .recv(|bytes| {
                    let result = self.host.send(bytes);
                    (result.unwrap_or(0), result)
                })
                .expect("established connection with readable bytes");
            match sent {
                Ok(0) | Err(Errno::EAGAIN) => self.writable = false,
                Err(Errno::EINTR) => {}
                Ok(_) => self.deadline = now + idle,
                Err(error) => return Err(error),
            }
        }
        if !self.write_closed && !guest.may_recv() {
            match self.host.shutdown_write() {
                Ok(()) => {
                    self.write_closed = true;
                    self.deadline = now + idle;
                }
                Err(Errno::EINTR) => {}
                Err(error) => return Err(error),
            }
        }

        // Keep readable state while guest capacity is exhausted, so its next
        // ACK/window update resumes buffered host data without losing a wakeup.
        if !self.read_eof && self.readable && guest.can_send() {
            let received = guest
                .send(|bytes| {
                    let result = self.host.receive(bytes);
                    (result.unwrap_or(0), result)
                })
                .expect("established connection with writable capacity");
            match received {
                Ok(0) => {
                    self.read_eof = true;
                    guest.close();
                    self.deadline = now + idle;
                }
                Ok(_) => self.deadline = now + idle,
                Err(Errno::EAGAIN) => self.readable = false,
                Err(Errno::EINTR) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn update_interest(
        &mut self,
        guest: &tcp::Socket<'_>,
        poller: &Poller,
        token: u64,
    ) -> Result<(), Errno> {
        let mut interest = 0;
        if !self.host.is_connected() {
            interest = EPOLLOUT;
        } else if self.established {
            if !self.write_closed && guest.can_recv() {
                interest |= EPOLLOUT;
            }
            if !self.read_eof && guest.can_send() {
                interest |= EPOLLIN;
            }
        }
        if interest != self.interest {
            let fd = self.host.descriptor();
            if interest == 0 {
                poller.remove(fd)?;
            } else if self.interest == 0 {
                poller.add(fd, token, interest)?;
            } else {
                poller.modify(fd, token, interest)?;
            }
            self.interest = interest;
        }
        Ok(())
    }
}
