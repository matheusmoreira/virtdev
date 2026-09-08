use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicUsize = AtomicUsize::new(0);

pub struct Backend {
    pub child: Child,
    pub directory: PathBuf,
}

impl Backend {
    pub fn start(options: &[String]) -> Self {
        Self::start_inner(options, false).0
    }

    pub fn monitored(options: &[String]) -> (Self, std::os::unix::net::UnixDatagram) {
        let (backend, sink) = Self::start_inner(options, true);
        (backend, sink.unwrap())
    }

    fn start_inner(
        options: &[String],
        monitor: bool,
    ) -> (Self, Option<std::os::unix::net::UnixDatagram>) {
        let directory = std::env::temp_dir().join(format!(
            "virtdev-net-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_virtdev-net"));
        let sink = monitor.then(|| {
            let path = directory.join("inspection.sock");
            let sink = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
            sink.set_nonblocking(true).unwrap();
            command.arg(format!("--inspect={}", path.display()));
            sink
        });
        let child = command
            .arg(format!(
                "--socket={}",
                directory.join("network.sock").display()
            ))
            .args(options)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        (Self { child, directory }, sink)
    }

    pub fn connect(&mut self) -> UnixStream {
        let start = Instant::now();
        loop {
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "backend exited before connection"
            );
            match UnixStream::connect(self.directory.join("network.sock")) {
                Ok(peer) => {
                    peer.set_nonblocking(true).unwrap();
                    return peer;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    ) => {}
                Err(error) => panic!("backend connect: {error}"),
            }
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "backend never listened"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn wait(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "backend did not shut down"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

pub struct Link {
    pub stream: UnixStream,
    pending: Vec<u8>,
    written: usize,
    decoder: network::stack::frame::FrameDecoder,
}

impl Link {
    pub fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            pending: Vec::new(),
            written: 0,
            decoder: network::stack::frame::FrameDecoder::new(),
        }
    }

    pub fn step(
        &mut self,
        outgoing: &mut std::collections::VecDeque<Vec<u8>>,
        incoming: &mut std::collections::VecDeque<Vec<u8>>,
    ) {
        if self.pending.is_empty() {
            if let Some(frame) = outgoing.pop_front() {
                self.pending
                    .extend_from_slice(&(frame.len() as u32).to_be_bytes());
                self.pending.extend_from_slice(&frame);
            }
        }
        if !self.pending.is_empty() {
            let end = (self.written + 97).min(self.pending.len());
            match self.stream.write(&self.pending[self.written..end]) {
                Ok(0) => panic!("backend stream closed during write"),
                Ok(n) => {
                    self.written += n;
                    if self.written == self.pending.len() {
                        self.pending.clear();
                        self.written = 0;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("stream write: {e}"),
            }
        }
        use network::stack::frame::{DecoderState, ReadEvent};
        self.decoder.compact();
        let n = self.decoder.writable().len().min(113);
        match self.stream.read(&mut self.decoder.writable()[..n]) {
            Ok(0) => panic!("backend stream closed during read"),
            Ok(n) => {
                self.decoder.apply_read(ReadEvent::Data(n)).unwrap();
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => panic!("stream read: {e}"),
        }
        loop {
            match self.decoder.next() {
                DecoderState::Frame(frame) => {
                    incoming.push_back(frame.to_vec());
                    self.decoder.consume_frame().unwrap();
                }
                DecoderState::NeedRead => break,
                state => panic!("invalid backend frame: {state:?}"),
            }
        }
    }
}
