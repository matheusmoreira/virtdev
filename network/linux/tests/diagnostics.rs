#![cfg(feature = "runtime")]

use std::io::ErrorKind;
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicUsize = AtomicUsize::new(0);
const TIMEOUT: Duration = Duration::from_secs(3);

struct Backend {
    directory: PathBuf,
    child: Option<Child>,
}

impl Backend {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "virtdev-diagnostics-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        Self {
            directory,
            child: None,
        }
    }

    fn start(&mut self, socket: &Path, options: &[String]) {
        self.child = Some(
            Command::new(env!("CARGO_BIN_EXE_virtdev-net"))
                .arg(format!("--socket={}", socket.display()))
                // Stdout is an inherited pipe here. Keep readiness separate
                // from stderr and check its exact bytes on success or failure.
                .arg("--ready-fd=1")
                .args(options)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
    }

    fn connect(&mut self, socket: &Path) -> UnixStream {
        let start = Instant::now();
        loop {
            assert!(self.child.as_mut().unwrap().try_wait().unwrap().is_none());
            match UnixStream::connect(socket) {
                Ok(peer) => return peer,
                Err(e)
                    if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {}
                Err(e) => panic!("connect: {e}"),
            }
            assert!(start.elapsed() < TIMEOUT, "backend did not listen");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn finish(&mut self) -> Output {
        let start = Instant::now();
        while self.child.as_mut().unwrap().try_wait().unwrap().is_none() {
            assert!(start.elapsed() < TIMEOUT, "backend did not exit");
            std::thread::sleep(Duration::from_millis(2));
        }
        self.child.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn assert_startup_failure(output: Output, diagnostic: &[u8]) {
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stdout.is_empty(),
        "failed startup published readiness"
    );
    assert_eq!(output.stderr, diagnostic);
}

#[test]
fn missing_inspection_endpoint_reports_inspection_and_enoent() {
    let mut backend = Backend::new();
    let socket = backend.directory.join("network.sock");
    let inspection = backend.directory.join("absent-monitor.sock");
    backend.start(&socket, &[format!("--inspect={}", inspection.display())]);
    assert_startup_failure(
        backend.finish(),
        b"virtdev-net: startup inspection failed (errno=2)\n",
    );
    assert!(!socket.exists());
    assert!(!inspection.exists());
}

#[test]
fn missing_bind_parent_reports_network_listener_and_enoent() {
    let mut backend = Backend::new();
    let socket = backend.directory.join("absent-directory/network.sock");
    backend.start(&socket, &[]);
    assert_startup_failure(
        backend.finish(),
        b"virtdev-net: startup network listener failed (errno=2)\n",
    );
    assert!(!socket.parent().unwrap().exists());
}

#[test]
fn occupied_endpoint_reports_eaddrinuse_and_preserves_listener() {
    let mut backend = Backend::new();
    let socket = backend.directory.join("network.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let before = std::fs::symlink_metadata(&socket).unwrap();
    backend.start(&socket, &[]);
    assert_startup_failure(
        backend.finish(),
        b"virtdev-net: startup network listener failed (errno=98)\n",
    );
    let after = std::fs::symlink_metadata(&socket).unwrap();
    assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
    let _peer = UnixStream::connect(&socket).unwrap();
    let _accepted = listener.accept().unwrap();
}

#[test]
fn successful_connection_preserves_readiness_records_and_clean_exit() {
    let mut backend = Backend::new();
    let socket = backend.directory.join("network.sock");
    backend.start(&socket, &[]);
    let peer = backend.connect(&socket);
    peer.shutdown(Shutdown::Write).unwrap();
    let output = backend.finish();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"listening\nconnected\n");
    assert_eq!(
        output.stderr,
        b"virtdev-net: listening\nvirtdev-net: connected\n"
    );
}
