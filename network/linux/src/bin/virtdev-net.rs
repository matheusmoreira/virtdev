#![no_std]
#![no_main]

//! Development executable. Production zones and launcher integration are
//! separate migration work; no endpoint is allowed by default.

use core::{arch::global_asm, ffi::CStr, panic::PanicInfo};
use linux::definitions::EPOLLIN;
use network_linux::io::{Errno, Event, Poller, UnixListener, monotonic_now};
use network_linux::monitor::Monitor;
use network_linux::reactor::{Reactor, State};
use network_linux::tcp::{TcpBuffers, TcpProxy, Timeouts};
use smoltcp::iface::SocketStorage;
use smoltcp::time::Duration;
use smoltcp::wire::Ipv4Address;

mod memory;

#[cfg(target_arch = "x86_64")]
global_asm!(
    ".global _start",
    ".type _start,@function",
    "_start:",
    "xor rbp, rbp",
    "mov rdi, rsp",
    "and rsp, -16",
    "call virtdev_entry",
    "ud2",
);

#[cfg(target_arch = "aarch64")]
global_asm!(
    ".global _start",
    ".type _start,%function",
    "_start:",
    "mov x29, xzr",
    "mov x30, xzr",
    "mov x0, sp",
    "bl virtdev_entry",
    "brk #0",
);

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("virtdev-net currently supports Linux x86_64 and aarch64");

const FLOWS: usize = 16;
const BUFFER_SIZE: usize = 4096;
const USAGE: &[u8] =
    b"usage: virtdev-net --socket=/absolute/private/path [--allow-tcp=IPv4:port] [--ssh-port=port] [--inspect=/absolute/monitor.sock]\n";

// SAFETY: only _start calls this function, with Linux's original process stack.
// argc and argv are kernel-initialized; all argument strings are NUL terminated
// and remain alive for the process lifetime. This function never returns.
#[unsafe(no_mangle)]
unsafe extern "C" fn virtdev_entry(stack: *const usize) -> ! {
    let argc = unsafe { *stack };
    if !(2..=5).contains(&argc) {
        message(USAGE);
        exit(2);
    }
    let argv = unsafe {
        core::slice::from_raw_parts(stack.add(1).cast::<*const core::ffi::c_char>(), argc)
    };
    let mut path = None;
    let mut endpoint = None;
    let mut inspection = None;
    let mut ssh = None;
    for &argument in &argv[1..] {
        let bytes = unsafe { CStr::from_ptr(argument) }.to_bytes();
        if let Some(value) = bytes.strip_prefix(b"--socket=") {
            if path.replace(value).is_some() {
                message(USAGE);
                exit(2);
            }
        } else if let Some(value) = bytes.strip_prefix(b"--inspect=") {
            if inspection.replace(value).is_some() {
                message(USAGE);
                exit(2);
            }
        } else if let Some(value) = bytes.strip_prefix(b"--ssh-port=") {
            let parsed = core::str::from_utf8(value)
                .ok()
                .and_then(|text| text.parse::<u16>().ok());
            if parsed.is_none() || ssh.replace(parsed.unwrap()).is_some() {
                message(USAGE);
                exit(2);
            }
        } else if let Some(value) = bytes.strip_prefix(b"--allow-tcp=") {
            let parsed = core::str::from_utf8(value).ok().and_then(|text| {
                let (address, port) = text.split_once(':')?;
                let port = port.parse::<u16>().ok().filter(|p| *p != 0)?;
                Some((address.parse::<Ipv4Address>().ok()?, port))
            });
            if parsed.is_none() || endpoint.replace(parsed.unwrap()).is_some() {
                message(USAGE);
                exit(2);
            }
        } else {
            message(USAGE);
            exit(2);
        }
    }
    let Some(path) = path else {
        message(USAGE);
        exit(2);
    };
    match run(path, endpoint, inspection, ssh) {
        Ok(()) => exit(0),
        Err(()) => {
            message(b"virtdev-net: backend stopped after transport or startup failure\n");
            exit(1);
        }
    }
}

fn run(
    path: &[u8],
    endpoint: Option<(Ipv4Address, u16)>,
    inspection: Option<&[u8]>,
    ssh: Option<u16>,
) -> Result<(), ()> {
    let now = monotonic_now().map_err(|_| ())?;
    let mut monitor = Monitor::new(inspection).map_err(|_| ())?;
    let mut storage = [SocketStorage::EMPTY; FLOWS];
    let mut buffers = [const { TcpBuffers::<BUFFER_SIZE>::new() }; FLOWS];
    let mut proxy =
        TcpProxy::new(now, &mut storage, &mut buffers, Timeouts::default()).map_err(|_| ())?;
    if let Some(port) = ssh {
        let port = proxy.listen_ssh(port).map_err(|_| ())?;
        message(b"virtdev-net: ssh-port=");
        let mut digits = [0u8; 5];
        let mut value = port;
        let mut offset = digits.len();
        loop {
            offset -= 1;
            digits[offset] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        message(&digits[offset..]);
        message(b"\n");
    }
    let listener = UnixListener::bind(path).map_err(|_| ())?;
    let accept_poller = Poller::new().map_err(|_| ())?;
    accept_poller
        .add(listener.descriptor(), 0, EPOLLIN)
        .map_err(|_| ())?;
    // Readiness records are for the development supervisor. The installed
    // launcher will need an ownership-checked readiness channel of its own.
    message(b"virtdev-net: listening\n");
    let deadline = now + Duration::from_secs(30);
    let stream = loop {
        if monotonic_now().map_err(|_| ())? >= deadline {
            return Err(());
        }
        match listener.accept() {
            Ok(stream) => break stream,
            Err(Errno::EAGAIN | Errno::EINTR) => {}
            Err(_) => return Err(()),
        }
        let mut events = [Event { events: 0, data: 0 }];
        match accept_poller.wait(&mut events, 100) {
            Ok(_) | Err(Errno::EINTR) => {}
            Err(_) => return Err(()),
        }
    };
    drop(accept_poller);
    drop(listener);
    let mut reactor = Reactor::new(stream, &proxy).map_err(|_| ())?;
    message(b"virtdev-net: connected\n");
    let mut admit =
        |key: &network::stack::TcpFlowKey| endpoint == Some((key.dst_addr, key.dst_port));
    loop {
        let now = monotonic_now().map_err(|_| ())?;
        match reactor
            .drive(now, &mut proxy, &mut admit, &mut monitor)
            .map_err(|_| ())?
        {
            State::Closed => return Ok(()),
            State::Yield => {}
            State::Idle => reactor
                .wait(now, proxy.poll_at(now), 1000)
                .map_err(|_| ())?,
        }
    }
}

fn message(bytes: &[u8]) {
    // Best effort, bounded diagnostics. No formatting allocation or retry loop.
    // SAFETY: bytes remains readable for its complete length during the call.
    let _ = unsafe { linux::system_calls::write(2, bytes.as_ptr(), bytes.len()) };
}

fn exit(code: i32) -> ! {
    let _ = linux::system_calls::exit_group(code);
    // exit_group cannot return on a normal Linux execution. Avoid unwinding if
    // an external syscall filter rejects it.
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    message(b"virtdev-net: fatal internal error\n");
    exit(101)
}
