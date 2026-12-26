"""Disposable full-protocol VM test; run in an unprivileged user/network namespace."""
from pathlib import Path
import argparse
import gc
import gzip
import io
import os
import re
import signal
import socket
import stat
import struct
import subprocess
import tarfile
import threading
import time

def require(condition, message):
    if not condition:
        raise RuntimeError(message)


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--output', type=Path, required=True, help='private scratch directory outside the source tree')
parser.add_argument('--prefix', type=Path, help='installed virtdev prefix to test (for example DESTDIR/usr)')
parser.add_argument('--ssh-idle-seconds', type=int, default=0,
                    help='hold an authenticated SSH command quiet for 0–600 seconds')
args = parser.parse_args()
source = Path(__file__).resolve().parents[2]
prefix = args.prefix or source
if not 0 <= args.ssh_idle_seconds <= 600:
    parser.error('--ssh-idle-seconds must be between 0 and 600')
if os.geteuid() != 0 or Path('/proc/self/uid_map').read_text().split()[1] == '0':
    parser.error('requires an unprivileged user/network namespace: unshare --user --map-root-user --net')
args.output.mkdir(mode=0o700, parents=True, exist_ok=True)
run = args.output / f'run-{time.time_ns()}'
here = run
run.mkdir(mode=0o700)
for setup_args in (
    ['link', 'set', 'lo', 'up'],
    ['addr', 'add', '192.0.2.1/32', 'dev', 'lo'],
    ['addr', 'add', '198.18.0.1/32', 'dev', 'lo'],
    ['-6', 'addr', 'add', '2001:db8::1/128', 'dev', 'lo', 'nodad'],
    ['-6', 'addr', 'add', '2001:db8::2/128', 'dev', 'lo', 'nodad'],
    ['route', 'replace', 'local', '198.18.0.1', 'dev', 'lo', 'table', 'local', 'mtu', '1280'],
    ['-6', 'route', 'replace', 'local', '2001:db8::2', 'dev', 'lo', 'table', 'local', 'mtu', '1280'],
    ['-6', 'route', 'del', 'local', '2001:db8::2', 'dev', 'lo', 'table', 'local', 'proto', 'kernel'],
):
    subprocess.run(['ip', *setup_args], check=True)
Path('/proc/sys/net/ipv4/ping_group_range').write_text('0 0\n')
subprocess.run(['cc', '-Os', '-static', '-s', '-Wall', '-Wextra',
                f'-DSSH_VERIFICATION_TIMEOUT_SECONDS={args.ssh_idle_seconds + 30}',
                '-o', str(here/'init'), str(Path(__file__).with_name('vm_init.c'))], check=True)
subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', str(run/'client-key')], check=True)
project = run/'store/projects/smoke'
project.mkdir(parents=True, mode=0o700)
(project/'guest-contract').write_text('ssh-host-identity=1\n')

def ssh_policy(script, *values):
    # Use the installed shared builder, including its pinned identity and
    # keepalive policy, rather than duplicating selected SSH flags here.
    return subprocess.check_output(
        ['bash', '-euc', 'source "$1/lib/virtdev/import"; shift; import ssh; ' + script,
         'vm-smoke', str(prefix), *values],
        env={**os.environ, 'VIRTDEV_HOME': str(run/'store')})

subprocess.run(['bash', '-euc', 'source "$1"; VIRTDEV_HOME="$2" fixture_identity smoke',
                'smoke', source/'tests/support/store.bash', run/'store'], check=True)
host_key = Path(os.fsdecode(ssh_policy('ssh_host_identity_require smoke; ssh_host_identity_key smoke')))

# An inert real pacman package: one marker file, no scripts or dependencies.
package = io.BytesIO()
with tarfile.open(fileobj=package, mode='w') as tar:
    for name, data in {'.PKGINFO': b'pkgname = virtdev-network-smoke\npkgver = 1.0-1\npkgdesc = controlled network smoke\narch = any\nsize = 20\n', 'usr/share/virtdev-network-smoke/result': b'package installed\n'}.items():
        info = tarfile.TarInfo(name); info.mode = 0o644; info.size = len(data); tar.addfile(info, io.BytesIO(data))
pkg = subprocess.check_output(['zstd', '-q', '-c'], input=package.getvalue())
del package
listener = socket.socket(); listener.bind(('192.0.2.1', 0)); listener.listen(2); listener.settimeout(35)
port = listener.getsockname()[1]
http = socket.socket(socket.AF_INET6); http.bind(('2001:db8::1', port)); http.listen(2); http.settimeout(35)
echo = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); echo.bind(('192.0.2.1', port)); echo.settimeout(35)
dns_udp = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM); dns_udp.bind(('2001:db8::1', 53)); dns_udp.settimeout(0.5)
dns_tcp = socket.socket(socket.AF_INET6); dns_tcp.bind(('2001:db8::1', 53)); dns_tcp.listen(4); dns_tcp.settimeout(0.5)
stopped = threading.Event()
errors = []
counters = {'dns_udp': 0, 'dns_tcp': 0, 'http': 0, 'udp_echo': 0}

def dns_reply(query, truncated=False):
    end = 12
    while query[end]: end += query[end] + 1
    end += 5
    kind = struct.unpack_from('!H', query, end-4)[0]
    result = bytearray(query[:end]); result[2:4] = b'\x83\x80' if truncated else b'\x81\x80'; result[6:12] = bytes(6)
    if not truncated and kind in (1, 28):
        data = socket.inet_pton(socket.AF_INET if kind == 1 else socket.AF_INET6, '192.0.2.1' if kind == 1 else '2001:db8::1')
        result[7] = 1; result += b'\xc0\x0c' + struct.pack('!HHIH', kind, 1, 60, len(data)) + data
    return result

def dns_service():
    while not stopped.is_set():
        try: query, peer = dns_udp.recvfrom(4096)
        except TimeoutError: continue
        dns_udp.sendto(dns_reply(query, True), peer); counters['dns_udp'] += 1

def read_exact(peer, length):
    data = b''
    while len(data) < length:
        block = peer.recv(length-len(data))
        require(block, 'incomplete DNS request')
        data += block
    return data

def dns_stream():
    while not stopped.is_set():
        try: peer, _ = dns_tcp.accept()
        except TimeoutError: continue
        with peer:
            peer.settimeout(5)
            while True:
                size = peer.recv(2)
                if not size: break
                if len(size) == 1: size += read_exact(peer, 1)
                query = read_exact(peer, int.from_bytes(size, 'big'))
                answer = dns_reply(query); peer.sendall(len(answer).to_bytes(2, 'big') + answer); counters['dns_tcp'] += 1

def http_service():
    peer, _ = http.accept()
    with peer:
        peer.settimeout(10); request = b''
        while b'\r\n\r\n' not in request:
            block = peer.recv(4096)
            require(block and len(request) + len(block) < 8192, 'invalid HTTP request')
            request += block
        require(request.startswith(b'GET /smoke.pkg.tar.zst '), 'incorrect package path')
        peer.sendall(f'HTTP/1.1 200 OK\r\nContent-Length: {len(pkg)}\r\nConnection: close\r\n\r\n'.encode() + pkg)
        counters['http'] += 1

def echo_service():
    data, peer = echo.recvfrom(65535)
    require(data == bytes(n % 251 for n in range(8192)), 'UDP payload mismatch')
    echo.sendto(bytes(b ^ 0x5a for b in data), peer); counters['udp_echo'] += 1

def start_thread(fn):
    def wrapped():
        try: fn()
        except Exception as error:
            if not stopped.is_set(): errors.append((fn.__name__, repr(error)))
    thread = threading.Thread(target=wrapped, daemon=True); thread.start(); return thread
threads = [start_thread(f) for f in (dns_service, dns_stream, http_service, echo_service)]

archive = bytearray(); names = set()
def entry(name, data=b'', mode=stat.S_IFREG | 0o644, rmajor=0, rminor=0):
    if name in names: return
    parent = name.rpartition('/')[0]
    if parent: entry(parent, mode=stat.S_IFDIR | 0o755)
    names.add(name)
    fields = (len(names), mode, 0, 0, 1, 0, len(data), 0, 0, rmajor, rminor, len(name)+1, 0)
    archive.extend(b'070701' + b''.join(f'{v:08x}'.encode() for v in fields)); archive.extend(name.encode()+b'\0'); archive.extend(b'\0'*(-len(archive)%4)); archive.extend(data); archive.extend(b'\0'*(-len(archive)%4))
def executable(path, target=None):
    path = Path(path); entry(target or str(path)[1:], path.read_bytes(), stat.S_IFREG | 0o755)
    for library in re.findall(r'(/[^\s()]+)', subprocess.check_output(['ldd', str(path)], text=True)):
        lib = Path(library); entry(str(lib)[1:], lib.read_bytes(), stat.S_IFREG | 0o755)
for directory in ('dev', 'proc', 'sys', 'run', 'tmp', 'var/empty', 'usr/share/empty.sshd', 'var/lib/pacman/local', 'var/cache/pacman/pkg', 'etc/pacman.d', 'root/.ssh'):
    entry(directory, mode=stat.S_IFDIR | (0o700 if directory.startswith('root') else 0o755))
entry('dev/console', mode=stat.S_IFCHR | 0o600, rmajor=5, rminor=1)
entry('init', (here/'init').read_bytes(), stat.S_IFREG | 0o755)
entry('target', f'192.0.2.1 {port}\n'.encode())
for line in subprocess.check_output(['modprobe', '--show-depends', 'virtio_net'], text=True).splitlines():
    if line.startswith('insmod '):
        path=Path(line.split()[1]); entry(path.name.removesuffix('.zst'), subprocess.check_output(['zstd','-dc',str(path)]))
for path in ('/usr/bin/sshd', '/usr/lib/ssh/sshd-auth', '/usr/lib/ssh/sshd-session', '/usr/bin/bash', '/usr/bin/sleep', '/usr/bin/curl', '/usr/bin/pacman'):
    executable(path)
executable('/usr/bin/bash', 'bin/sh')
entry('etc/passwd', b'root:x:0:0:root:/root:/bin/sh\nsshd:x:74:74:sshd:/var/empty:/bin/sh\nnobody:x:65534:65534:nobody:/var/empty:/bin/sh\n')
entry('etc/group', b'root:x:0:\nsshd:x:74:\nnobody:x:65534:\n')
entry('etc/shadow', b'root:x:20000:0:99999:7:::\n', stat.S_IFREG | 0o600)
entry('etc/nsswitch.conf', b'passwd: files\ngroup: files\nshadow: files\nhosts: dns\n')
entry('etc/resolv.conf', b'nameserver 2001:db8::1\noptions timeout:2 attempts:2\n')
entry('etc/sshd_config', b'Port 22\nHostKey /etc/ssh_host_ed25519_key\nUsePAM no\nPasswordAuthentication no\nPermitRootLogin prohibit-password\nAuthorizedKeysFile /root/.ssh/authorized_keys\nPidFile /run/sshd.pid\nLogLevel VERBOSE\n')
entry('etc/ssh_host_ed25519_key', host_key.read_bytes(), stat.S_IFREG | 0o600)
entry('root/.ssh/authorized_keys', (run/'client-key.pub').read_bytes(), stat.S_IFREG | 0o600)
entry('etc/pacman.conf', b'[options]\nArchitecture = auto\nSigLevel = Never\nLocalFileSigLevel = Never\n')
entry('TRAILER!!!')
(here/'initramfs.cpio').write_bytes(gzip.compress(archive, compresslevel=6, mtime=0))
del archive; gc.collect()
processes=[]; files=[]
def spawn(argv, log):
    output=open(run/log,'wb'); files.append(output); child=subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT, start_new_session=True); processes.append(child); return child
def ready(path, child):
    start=time.monotonic()
    while not path.exists():
        require(child.poll() is None, 'child died before socket')
        require(time.monotonic() - start < 5, 'socket readiness timeout')
        time.sleep(.01)
try:
    monitor_path=run/'inspect.sock'; monitor=spawn(['python3','-B',str(prefix/'libexec/virtdev/virtdev-inspect-packets'), '--socket',str(monitor_path),'--pcap',str(run/'capture.pcap')], 'inspection.log'); ready(monitor_path,monitor)
    reserve=socket.socket(); reserve.bind(('127.0.0.1',0)); ssh_port=reserve.getsockname()[1]; reserve.close()
    supervisor=[str(prefix/'libexec/virtdev/virtdev-netexec'),'--runtime-dir',str(run),'--zone','full','--forward',str(ssh_port),'--inspect',str(monitor_path),'--']
    nic = ssh_policy('import qemu; declare -a nic=(); qemu_network_command nic "$1"; '
                     'printf "%s\\0" "${nic[@]}"', str(run))
    nic_args = [os.fsdecode(part) for part in nic.removesuffix(b'\0').split(b'\0')]
    require(len(nic_args) == 4 and nic_args[0::2] == ['-netdev', '-device'] and
            'ctrl_guest_offloads=off' in nic_args[3], 'unexpected NIC arguments')
    qemu=spawn([*supervisor,'qemu-system-x86_64','-enable-kvm','-cpu','host','-machine','q35','-m','512','-smp','1','-nodefaults','-no-reboot','-display','none','-serial','stdio','-monitor','none','-kernel','/boot/vmlinuz-linux','-initrd',str(here/'initramfs.cpio'),'-append','console=ttyS0 rdinit=/init panic=-1',*nic_args],'guest.log')
    with listener.accept()[0] as peer:
        peer.settimeout(15); data=bytearray()
        while block := peer.recv(4096):
            data.extend(block)
            require(len(data) <= 65536, 'oversize TCP transfer')
        require(data == bytes(n % 251 for n in range(65536)), 'TCP payload mismatch')
        peer.sendall(bytes(b ^ 0x5a for b in data))
        peer.shutdown(socket.SHUT_WR)
    transport = ssh_policy('declare -a transport=(); '
                           'ssh_transport_argv transport batch smoke "$1" "$2" /dev/null; '
                           'printf "%s\\0" "${transport[@]}"', str(run/'client-key'), str(ssh_port))
    ssh = [os.fsdecode(part) for part in transport.removesuffix(b'\0').split(b'\0')]
    command = f'sleep {args.ssh_idle_seconds}; printf ssh-verified > /ssh-ok'
    # This network-only fixture owns a private network namespace and launches
    # netexec directly. No systemd user manager or shared names exist here.
    # test-ssh-transport separately exercises the live OpenSSH fd handoff.
    ssh[1:1] = ['-oProxyCommand=none', '-oProxyUseFdpass=no']
    started = time.monotonic()
    subprocess.run([*ssh, '-o', 'ConnectTimeout=3', 'root@127.0.0.1', command],
                   check=True, timeout=args.ssh_idle_seconds + 15)
    require(time.monotonic() - started >= args.ssh_idle_seconds, 'short SSH session')
    require(qemu.wait(timeout=30) == 0, 'guest launch failed')
    require((run/'network.stopped').read_bytes() == (run/'network.owner').read_bytes(),
            'supervisor shutdown unconfirmed')
    monitor.send_signal(signal.SIGINT)
    require(monitor.wait(timeout=3) == 0, 'inspection failed')
    require(b'VIRTDEV_SMOKE_PASSED' in (run/'guest.log').read_bytes(), 'guest checks failed')
    require(not errors, errors)
    require(all(counters.values()), counters)
    capture = (run/'capture.pcap').read_bytes()
    require(capture[:4] == b'\xd4\xc3\xb2\xa1', 'expected little-endian PCAP')
    offset = 24
    found = False
    while offset < len(capture):
        _, _, size, length = struct.unpack_from('<IIII', capture, offset)
        offset += 16
        require(size == length and 14 <= size <= 1514 and offset+size <= len(capture),
                'invalid captured Ethernet frame')
        frame = capture[offset:offset+size]
        if frame[12:14] == b'\x08\x00' and frame[23:24] == b'\x06' and frame[30:34] == socket.inet_aton('192.0.2.1'):
            tcp = 14 + 4 * (frame[14] & 15)
            found |= frame[tcp+2:tcp+4] == struct.pack('!H', port)
        offset += size
    require(found, 'expected guest TCP connection missing from capture')
    print('PASS: DHCP, SLAAC, real SSH, dual-stack ping/refusal/MTU errors, 65536 TCP bytes, 8192 fragmented UDP bytes, IPv6-only DNS with TCP fallback, IPv6 HTTP package download and pacman install', counters, 'SSH quiet seconds:', args.ssh_idle_seconds, 'logs:',run)
finally:
    stopped.set()
    for child in reversed(processes):
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=4)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait(timeout=3)
    for sock in (listener,http,echo,dns_udp,dns_tcp): sock.close()
    for file in files: file.close()
