//! Bounded QEMU Unix stream driver. Each drive has a fixed work budget, and
//! retains decoded input and output cursors until the complete frame is used.

use linux::definitions::{EPOLLIN, EPOLLOUT};
use network::stack::frame::{DecoderState, FrameDecoder, PendingFrameWrite, ReadEvent, WriteEvent};
use network::stack::netstack::IngestOutcome;
use network::stack::{LoadError, TcpFlowKey};
use smoltcp::time::Instant;

use crate::io::{Errno, Event, Poller, UnixStream};
use crate::tcp::TcpProxy;

const WORK_BUDGET: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Io(Errno),
    OversizedFrame,
    TruncatedFrame,
    InvalidState,
}

impl From<Errno> for Error {
    fn from(error: Errno) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    /// No immediately available work; wait on readiness and flow deadlines.
    Idle,
    /// The work budget was consumed. Recheck the clock before driving again.
    Yield,
    /// QEMU closed its write side between frames. Drop the per-VM backend and
    /// its host flows; no reconnect can inherit a previous VM's network state.
    Closed,
}

/// One observation per completely decoded ingress or completely sent egress
/// frame. Queued ingress is not proof of delivery to a host endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation {
    Ingress(IngestOutcome),
    Egress,
}

/// Observers must bound their own work/storage and must not block the reactor.
/// A slow observer should drop capture records and count them, not delay traffic.
pub trait Observer {
    fn frame(&mut self, now: Instant, observation: Observation, frame: &[u8]);
}

impl Observer for () {
    fn frame(&mut self, _: Instant, _: Observation, _: &[u8]) {}
}

pub struct Reactor {
    stream: UnixStream,
    decoder: FrameDecoder,
    written: usize,
    poller: Poller,
    interest: u32,
}

impl Reactor {
    /// The proxy's readiness descriptor must remain alive and unchanged for
    /// this reactor's lifetime. The stream is exclusively owned here.
    pub fn new<const FLOWS: usize>(
        stream: UnixStream,
        proxy: &TcpProxy<'_, FLOWS>,
    ) -> Result<Self, Errno> {
        let poller = Poller::new()?;
        poller.add(stream.descriptor(), 0, EPOLLIN)?;
        poller.add(proxy.readiness_descriptor(), 1, EPOLLIN)?;
        Ok(Self {
            stream,
            decoder: FrameDecoder::new(),
            written: 0,
            poller,
            interest: EPOLLIN,
        })
    }

    pub fn drive<const FLOWS: usize>(
        &mut self,
        now: Instant,
        proxy: &mut TcpProxy<'_, FLOWS>,
        admit: &mut impl FnMut(&TcpFlowKey) -> bool,
        observer: &mut impl Observer,
    ) -> Result<State, Error> {
        for _ in 0..WORK_BUDGET {
            let mut progress = false;
            match self.decoder.next() {
                DecoderState::Frame(frame) => match proxy.ingest(now, frame, &mut *admit) {
                    Ok(outcome) => {
                        observer.frame(now, Observation::Ingress(outcome), frame);
                        self.decoder
                            .consume_frame()
                            .map_err(|_| Error::InvalidState)?;
                        progress = true;
                    }
                    Err(LoadError::Occupied) => {}
                    Err(LoadError::Oversized) => return Err(Error::OversizedFrame),
                },
                DecoderState::NeedRead => {
                    self.decoder.compact();
                    let event = match self.stream.receive(self.decoder.writable()) {
                        Ok(0) => ReadEvent::Eof,
                        Ok(n) => ReadEvent::Data(n),
                        Err(Errno::EAGAIN) => ReadEvent::WouldBlock,
                        Err(Errno::EINTR) => ReadEvent::Interrupted,
                        Err(error) => return Err(error.into()),
                    };
                    progress = !matches!(event, ReadEvent::WouldBlock);
                    self.decoder
                        .apply_read(event)
                        .map_err(|_| Error::InvalidState)?;
                }
                DecoderState::Oversized => return Err(Error::OversizedFrame),
                DecoderState::TruncatedEof => return Err(Error::TruncatedFrame),
                DecoderState::CleanEof => return Ok(State::Closed),
            }

            proxy.poll(now)?;
            if let Some(frame) = proxy.outbound() {
                // Reconstruct a borrowed cursor over the frame retained by the
                // proxy. No self-referential storage or unbounded queue needed.
                let mut pending = PendingFrameWrite::new(frame).map_err(|_| Error::InvalidState)?;
                pending
                    .apply_write(WriteEvent::Written(self.written))
                    .map_err(|_| Error::InvalidState)?;
                let (prefix, payload) = pending.parts();
                let bytes = if prefix.is_empty() { payload } else { prefix };
                match self.stream.send(bytes) {
                    Ok(0) => return Err(Errno::EPIPE.into()),
                    Ok(n) => {
                        pending
                            .apply_write(WriteEvent::Written(n))
                            .map_err(|_| Error::InvalidState)?;
                        self.written += n;
                        if pending.is_complete() {
                            observer.frame(now, Observation::Egress, frame);
                            proxy.clear_outbound();
                            self.written = 0;
                        }
                        progress = true;
                    }
                    Err(Errno::EAGAIN) => {}
                    Err(Errno::EINTR) => progress = true,
                    Err(error) => return Err(error.into()),
                }
            }
            if !progress {
                self.update_interest(proxy.outbound().is_some())?;
                return Ok(State::Idle);
            }
        }
        Ok(State::Yield)
    }

    fn update_interest(&mut self, outbound: bool) -> Result<(), Errno> {
        // Do not watch readability when a decoded frame is waiting for output
        // capacity. Otherwise a busy guest could keep a blocked writer spinning.
        let mut interest = if matches!(self.decoder.next(), DecoderState::NeedRead) {
            EPOLLIN
        } else {
            0
        };
        if outbound {
            interest |= EPOLLOUT;
        }
        if interest != self.interest {
            self.poller.modify(self.stream.descriptor(), 0, interest)?;
            self.interest = interest;
        }
        Ok(())
    }

    /// Sleep only after drive returns Idle. EINTR returns to the caller so it
    /// can re-read the monotonic clock. cap_ms bounds shutdown/control latency.
    pub fn wait(&self, now: Instant, deadline: Option<Instant>, cap_ms: u32) -> Result<(), Errno> {
        let timeout = wait_timeout(now, deadline, cap_ms);
        let mut events = [const { Event { events: 0, data: 0 } }; 2];
        match self.poller.wait(&mut events, timeout) {
            Ok(_) | Err(Errno::EINTR) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn wait_timeout(now: Instant, deadline: Option<Instant>, cap_ms: u32) -> i32 {
    let cap = i64::from(cap_ms.min(i32::MAX as u32));
    deadline.map_or(cap, |t| {
        t.total_millis()
            .saturating_sub(now.total_millis())
            .clamp(0, cap)
    }) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_are_bounded_and_expired_deadlines_never_sleep() {
        let now = Instant::from_millis(5000);
        assert_eq!(wait_timeout(now, None, 1000), 1000);
        assert_eq!(wait_timeout(now, Some(Instant::ZERO), 1000), 0);
        assert_eq!(
            wait_timeout(
                now,
                Some(now + smoltcp::time::Duration::from_millis(15)),
                1000
            ),
            15
        );
        assert_eq!(
            wait_timeout(now, Some(Instant::from_micros(i64::MAX)), u32::MAX),
            i32::MAX
        );
    }
}
