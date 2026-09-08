//! Fixed UDP peer pool, one fragment assembly and one retained reply per VM.
use crate::io::{Errno, FileDescriptor, Poller, UdpSocket};
use linux::definitions::EPOLLIN;
use network::stack::{
    FlowKey,
    datagram::{self, Assembly, Output},
    netstack::{IngestOutcome, NetStack},
};
use smoltcp::{
    time::{Duration, Instant},
    wire::EthernetAddress,
};

struct Flow {
    key: FlowKey,
    mac: EthernetAddress,
    socket: UdpSocket,
    deadline: Instant,
    watched: bool,
}

pub struct UdpProxy<const FLOWS: usize> {
    flows: [Option<Flow>; FLOWS],
    assembly: Assembly,
    output: Output,
    poller: Poller,
    cursor: usize,
    pub dropped: u64,
}

impl<const FLOWS: usize> UdpProxy<FLOWS> {
    pub fn new() -> Result<Self, Errno> {
        if FLOWS == 0 {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            flows: core::array::from_fn(|_| None),
            assembly: Assembly::new(),
            output: Output::new(),
            poller: Poller::new()?,
            cursor: 0,
            dropped: 0,
        })
    }
    pub fn descriptor(&self) -> FileDescriptor {
        self.poller.descriptor()
    }
    pub fn len(&self) -> usize {
        self.flows.iter().filter(|f| f.is_some()).count()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.flows
            .iter()
            .filter_map(|f| f.as_ref().map(|f| f.deadline))
            .chain(self.assembly.deadline())
            .min()
    }
    pub fn ingest(
        &mut self,
        now: Instant,
        frame: &[u8],
        admit: impl FnOnce(&FlowKey) -> bool,
    ) -> Option<IngestOutcome> {
        let part = match datagram::parse(frame) {
            Ok(Some(part)) => part,
            Ok(None) => return None,
            Err(()) => {
                self.dropped = self.dropped.saturating_add(1);
                return Some(IngestOutcome::DroppedInvalidDestination);
            }
        };
        let data = if part.fragmented {
            match self.assembly.push(now, &part) {
                Ok(Some(data)) => data,
                Ok(None) => return Some(IngestOutcome::Queued),
                Err(()) => {
                    self.dropped = self.dropped.saturating_add(1);
                    return Some(IngestOutcome::DroppedInvalidDestination);
                }
            }
        } else {
            part.data
        };
        let key = match datagram::udp_key(part.identity, data) {
            Ok(key) => key,
            Err(()) => {
                self.dropped = self.dropped.saturating_add(1);
                return Some(IngestOutcome::DroppedInvalidDestination);
            }
        };
        for flow in &mut self.flows {
            if flow.as_ref().is_some_and(|f| now >= f.deadline) {
                *flow = None;
            }
        }
        let existing = self
            .flows
            .iter()
            .position(|f| f.as_ref().is_some_and(|f| f.key == key));
        let index = if let Some(index) = existing {
            index
        } else {
            if !admit(&key) {
                return Some(IngestOutcome::Denied(key));
            }
            let Some(index) = self.flows.iter().position(|f| f.is_none()) else {
                return Some(IngestOutcome::Denied(key));
            };
            let socket = match UdpSocket::connect(
                network::filter::host_destination(key.dst_addr),
                key.dst_port,
            ) {
                Ok(socket) => socket,
                Err(_) => return Some(IngestOutcome::Denied(key)),
            };
            self.flows[index] = Some(Flow {
                key,
                mac: part.identity.mac,
                socket,
                deadline: now + Duration::from_secs(60),
                watched: false,
            });
            index
        };
        let flow = self.flows[index].as_mut().unwrap();
        // One atomic send attempt. Congestion loses a complete datagram, as on
        // any bounded UDP network; never retain or send only its prefix.
        if flow.socket.send(&data[8..]).is_err() {
            self.dropped = self.dropped.saturating_add(1);
            Some(IngestOutcome::Denied(key))
        } else {
            flow.deadline = now + Duration::from_secs(60);
            Some(IngestOutcome::Queued)
        }
    }
    pub fn poll(&mut self, now: Instant, stack: &mut NetStack) -> Result<(), Errno> {
        self.assembly.expire(now);
        for flow in &mut self.flows {
            if flow.as_ref().is_some_and(|f| now >= f.deadline) {
                *flow = None;
            }
        }
        if stack.outbound().is_none() && !self.output.pending() {
            for _ in 0..FLOWS {
                let index = self.cursor;
                self.cursor = (self.cursor + 1) % FLOWS;
                let Some(flow) = &mut self.flows[index] else {
                    continue;
                };
                match flow.socket.receive(&mut self.output.data[8..]) {
                    Ok(len) => {
                        if self.output.start(flow.key, flow.mac, len).is_ok() {
                            flow.deadline = now + Duration::from_secs(60);
                            break;
                        }
                        self.dropped = self.dropped.saturating_add(1);
                    }
                    Err(Errno::EAGAIN | Errno::EINTR) => {}
                    Err(_) => {
                        self.dropped = self.dropped.saturating_add(1);
                        self.flows[index] = None;
                    }
                }
            }
        }
        if stack.outbound().is_none() {
            let mut frame = [0; 1514];
            if let Some(len) = self.output.emit(&mut frame) {
                stack
                    .queue_outbound(&frame[..len])
                    .map_err(|_| Errno::EIO)?;
            }
        }
        let watch = stack.outbound().is_none() && !self.output.pending();
        for (index, flow) in self.flows.iter_mut().enumerate() {
            let Some(flow) = flow else {
                continue;
            };
            if watch != flow.watched {
                if watch {
                    self.poller
                        .add(flow.socket.descriptor(), index as u64, EPOLLIN)?;
                } else {
                    self.poller.remove(flow.socket.descriptor())?;
                }
                flow.watched = watch;
            }
        }
        Ok(())
    }
}
