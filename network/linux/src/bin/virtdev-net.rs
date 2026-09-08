#![no_std]
#![no_main]

//! Per-VM userspace networking. No guest egress is allowed by default.

use core::{arch::global_asm, ffi::CStr, panic::PanicInfo};
use linux::definitions::EPOLLIN;
use network::filter::{HostPort, Policy, Zone};
use network::stack::Protocol;
use network_linux::io::{Errno, Event, Poller, UnixListener, monotonic_now};
use network_linux::monitor::Monitor;
use network_linux::reactor::{Reactor, State};
use network_linux::route::RouteLookup;
use network_linux::tcp::{TcpBuffers, TcpProxy, Timeouts};
use smoltcp::iface::SocketStorage;
use smoltcp::time::Duration;
use smoltcp::wire::IpAddress;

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
    b"usage: virtdev-net --socket=/absolute/private/path [--allow-tcp=address:port] [--allow-udp=address:port] [--ssh-port=port] [--inspect=/absolute/monitor.sock] [--zone=none|wan|lan|full] [--host-port=port:tcp|udp]\n";

// SAFETY: only _start calls this function, with Linux's original process stack.
// argc and argv are kernel-initialized; all argument strings are NUL terminated
// and remain alive for the process lifetime. This function never returns.
#[unsafe(no_mangle)]
unsafe extern "C" fn virtdev_entry(stack: *const usize) -> ! {
    let argc = unsafe { *stack };
    if !(2..=136).contains(&argc) {
        message(USAGE);
        exit(2);
    }
    let argv = unsafe {
        core::slice::from_raw_parts(stack.add(1).cast::<*const core::ffi::c_char>(), argc)
    };
    let mut path = None;
    let mut endpoint = None;
    let mut udp_endpoint = None;
    let mut inspection = None;
    let mut ssh = None;
    let mut ready_fd = None;
    let mut policy = Policy::new(Zone::None);
    let mut zone = None;
    for &argument in &argv[1..] {
        let bytes = unsafe { CStr::from_ptr(argument) }.to_bytes();
        if let Some(value) = bytes.strip_prefix(b"--socket=") {
            if path.replace(value).is_some() {
                message(USAGE);
                exit(2);
            }
        } else if let Some(value) = bytes.strip_prefix(b"--zone=") {
            let parsed = core::str::from_utf8(value)
                .ok()
                .and_then(|s| s.parse::<Zone>().ok());
            if parsed.is_none() || zone.replace(parsed.unwrap()).is_some() {
                message(USAGE);
                exit(2);
            }
        } else if let Some(value) = bytes.strip_prefix(b"--host-port=") {
            let parsed = core::str::from_utf8(value).ok().and_then(|s| {
                let (port, protocol) = s.split_once(':')?;
                Some(HostPort {
                    port: port.parse().ok()?,
                    protocol: match protocol {
                        "tcp" => Protocol::Tcp,
                        "udp" => Protocol::Udp,
                        _ => return None,
                    },
                })
            });
            if parsed.is_none() || policy.add_port(parsed.unwrap()).is_err() {
                message(USAGE);
                exit(2);
            }
        } else if let Some(value) = bytes.strip_prefix(b"--inspect=") {
            if inspection.replace(value).is_some() {
                message(USAGE);
                exit(2);
            }
        } else if let Some(value) = bytes.strip_prefix(b"--ready-fd=") {
            let parsed = core::str::from_utf8(value)
                .ok()
                .and_then(|text| text.parse::<i32>().ok())
                .filter(|fd| *fd >= 0);
            if parsed.is_none() || ready_fd.replace(parsed.unwrap()).is_some() {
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
        } else if let Some(value) = bytes
            .strip_prefix(b"--allow-tcp=")
            .or_else(|| bytes.strip_prefix(b"--allow-udp="))
        {
            let endpoint = if bytes.starts_with(b"--allow-udp=") {
                &mut udp_endpoint
            } else {
                &mut endpoint
            };
            let parsed = core::str::from_utf8(value).ok().and_then(|text| {
                let (address, port) = text.rsplit_once(':')?;
                let address = address
                    .strip_prefix('[')
                    .and_then(|a| a.strip_suffix(']'))
                    .unwrap_or(address);
                let port = port.parse::<u16>().ok().filter(|p| *p != 0)?;
                Some((address.parse::<IpAddress>().ok()?, port))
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
    if (zone.is_some() && (endpoint.is_some() || udp_endpoint.is_some()))
        || (zone.is_none() && policy.hostmap())
    {
        message(USAGE);
        exit(2);
    }
    let policy = zone.map(|zone| {
        policy.base = zone;
        policy
    });
    match run(
        path,
        endpoint,
        inspection,
        ssh,
        udp_endpoint,
        policy,
        ready_fd,
    ) {
        Ok(()) => exit(0),
        Err(()) => {
            message(b"virtdev-net: backend stopped after transport or startup failure\n");
            exit(1);
        }
    }
}

fn run(
    path: &[u8],
    endpoint: Option<(IpAddress, u16)>,
    inspection: Option<&[u8]>,
    ssh: Option<u16>,
    udp_endpoint: Option<(IpAddress, u16)>,
    policy: Option<Policy>,
    ready_fd: Option<i32>,
) -> Result<(), ()> {
    let now = monotonic_now().map_err(|_| ())?;
    let mut monitor = Monitor::new(inspection).map_err(|_| ())?;
    let mut storage = [SocketStorage::EMPTY; FLOWS];
    let mut buffers = [const { TcpBuffers::<BUFFER_SIZE>::new() }; FLOWS];
    let mut ping = network_linux::icmp::PingProxy::new().map_err(|_| ())?;
    let mut udp = network_linux::udp::UdpProxy::new().map_err(|_| ())?;
    let mut proxy =
        TcpProxy::new(now, &mut storage, &mut buffers, Timeouts::default()).map_err(|_| ())?;
    proxy.enable_udp(&mut udp).map_err(|_| ())?;
    proxy.enable_ping(&mut ping).map_err(|_| ())?;
    let mut routes = policy
        .as_ref()
        .map(|_| RouteLookup::new())
        .transpose()
        .map_err(|_| ())?;
    if let Some(routes) = &routes {
        proxy
            .watch_policy_changes(routes.descriptor())
            .map_err(|_| ())?;
    }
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
    message(b"virtdev-net: listening\n");
    ready(ready_fd, b"listening\n")?;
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
    ready(ready_fd, b"connected\n")?;
    if let Some(fd) = ready_fd {
        // SAFETY: the inherited readiness descriptor is consumed by this process.
        unsafe {
            linux::system_calls::close(fd).map_err(|_| ())?;
        }
    }
    loop {
        if routes.as_ref().is_some_and(|routes| routes.changed()) {
            message(b"virtdev-net: host routing changed; restart required\n");
            return Err(());
        }
        let now = monotonic_now().map_err(|_| ())?;
        let mut admit = |key: &network::stack::FlowKey| {
            if let (Some(policy), Some(routes)) = (&policy, &mut routes) {
                let destination = network::filter::host_destination(key.dst_addr);
                return routes
                    .is_host(destination)
                    .is_ok_and(|host| policy.allows(key, host));
            }
            let granted = match key.protocol {
                Protocol::Tcp => endpoint,
                Protocol::Udp => udp_endpoint,
                Protocol::Icmp => None,
            };
            granted == Some((key.dst_addr, key.dst_port))
        };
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

// Two small records on a private inherited pipe: first all listeners and policy
// resources exist, then QEMU has connected and its reactor is installed. A short
// or failed write aborts startup; no filesystem path is accepted as authority.
fn ready(fd: Option<i32>, bytes: &[u8]) -> Result<(), ()> {
    if let Some(fd) = fd {
        // SAFETY: bytes is readable throughout this bounded write.
        let count = unsafe { linux::system_calls::write(fd, bytes.as_ptr(), bytes.len()) }
            .map_err(|_| ())?;
        if count != bytes.len() {
            return Err(());
        }
    }
    Ok(())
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
