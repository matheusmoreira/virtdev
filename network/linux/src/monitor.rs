//! Nonblocking per-VM full-frame inspection stream. No capture queue or reader
//! control input: a slow/disconnected observer loses records, never traffic.

use network::stack::frame::MAX_FRAME_LEN;
use network::stack::netstack::IngestOutcome;
use smoltcp::time::Instant;

use crate::io::{Errno, UnixDatagram};
use crate::reactor::{Observation, Observer};

pub const HEADER_LEN: usize = 32;
pub const MAX_RECORD_LEN: usize = HEADER_LEN + MAX_FRAME_LEN;

/// Counts survive observer errors. Saturation never wraps a large count to zero.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Counters {
    pub ingress_frames: u64,
    pub ingress_bytes: u64,
    pub egress_frames: u64,
    pub egress_bytes: u64,
    pub denied_frames: u64,
    pub invalid_frames: u64,
    pub capture_drops: u64,
}

/// Optional observer output and always-on counters. Each record is one Unix
/// datagram containing a 32-byte header followed by the complete Ethernet frame.
pub struct Monitor {
    sink: Option<UnixDatagram>,
    sequence: u64,
    counters: Counters,
}

impl Monitor {
    pub fn new(path: Option<&[u8]>) -> Result<Self, Errno> {
        Ok(Self {
            sink: path.map(UnixDatagram::connect).transpose()?,
            sequence: 0,
            counters: Counters::default(),
        })
    }

    pub fn counters(&self) -> Counters {
        self.counters
    }
}

impl Observer for Monitor {
    fn frame(&mut self, now: Instant, observation: Observation, frame: &[u8]) {
        let (direction, outcome) = match observation {
            Observation::Ingress(outcome) => {
                self.counters.ingress_frames = self.counters.ingress_frames.saturating_add(1);
                self.counters.ingress_bytes = self
                    .counters
                    .ingress_bytes
                    .saturating_add(frame.len() as u64);
                let disposition = match outcome {
                    IngestOutcome::Queued => 0,
                    IngestOutcome::Denied(_) => {
                        self.counters.denied_frames = self.counters.denied_frames.saturating_add(1);
                        1
                    }
                    IngestOutcome::DroppedInvalidDestination => {
                        self.counters.invalid_frames =
                            self.counters.invalid_frames.saturating_add(1);
                        2
                    }
                    IngestOutcome::DroppedInvalidSource => {
                        self.counters.invalid_frames =
                            self.counters.invalid_frames.saturating_add(1);
                        3
                    }
                };
                (0, disposition)
            }
            Observation::Egress => {
                self.counters.egress_frames = self.counters.egress_frames.saturating_add(1);
                self.counters.egress_bytes = self
                    .counters
                    .egress_bytes
                    .saturating_add(frame.len() as u64);
                (1, 0)
            }
        };
        self.sequence = self.sequence.saturating_add(1);
        let Some(sink) = &mut self.sink else { return };
        if frame.len() > MAX_FRAME_LEN || now.total_micros() < 0 {
            self.counters.capture_drops = self.counters.capture_drops.saturating_add(1);
            return;
        }
        let mut record = [0; MAX_RECORD_LEN];
        record[..4].copy_from_slice(b"VDN1");
        record[4..12].copy_from_slice(&self.sequence.to_le_bytes());
        record[12..20].copy_from_slice(&(now.total_micros() as u64).to_le_bytes());
        record[20..28].copy_from_slice(&self.counters.capture_drops.to_le_bytes());
        record[28] = direction;
        record[29] = outcome;
        record[30..32].copy_from_slice(&(frame.len() as u16).to_le_bytes());
        record[HEADER_LEN..HEADER_LEN + frame.len()].copy_from_slice(frame);
        if sink.send(&record[..HEADER_LEN + frame.len()]).is_err() {
            self.counters.capture_drops = self.counters.capture_drops.saturating_add(1);
        }
    }
}
