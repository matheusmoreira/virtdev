"""Real backend/supervisor process ownership and inherited-pipe readiness."""
import ctypes
import os
from pathlib import Path
import signal
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
PREFIX = Path(os.environ.get('VIRTDEV_TEST_PREFIX', ROOT))
CONNECT = '''import os, socket, sys, time
s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1])
open(sys.argv[2], 'w').write(str(os.getpid()))
if sys.argv[3] != 'wait': sys.exit(int(sys.argv[3]))
while True: time.sleep(.1)
'''

class Supervisor(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='vdn-')
        self.path = Path(self.temp.name)
        self.children = []
        self.logs = []

    def tearDown(self):
        for child in self.children:
            if child.poll() is None: child.terminate()
            try: child.wait(timeout=5)
            except subprocess.TimeoutExpired: child.kill(); child.wait()
        for log in self.logs: log.close()
        self.temp.cleanup()

    def launch(self, mode='wait', port=None, command=None, env=None):
        args = [str(PREFIX/'libexec/virtdev/virtdev-netexec'), '--runtime-dir', str(self.path), '--zone', 'none']
        if port is not None: args += ['--forward', str(port)]
        if command is None:
            command = [sys.executable, '-c', CONNECT, str(self.path/'network.sock'), str(self.path/'qemu.pid'), mode]
        log = (self.path/f'log-{len(self.logs)}').open('wb'); self.logs.append(log)
        child = subprocess.Popen([*args, '--', *command], stdout=log, stderr=subprocess.STDOUT, env=env)
        self.children.append(child)
        return child

    def until(self, condition):
        end = time.monotonic()+7
        while time.monotonic() < end:
            if condition(): return
            time.sleep(.02)
        self.fail('deadline: '+''.join(p.read_text() for p in self.path.glob('log-*')))

    def record(self):
        try: return (self.path/'network.state').read_text().split()
        except FileNotFoundError: return []

    def ready(self):
        return len(self.record()) == 5 and self.record()[1] == 'ready'

    def proof(self, port=''):
        return subprocess.run(['bash','-c', 'source "$1/lib/virtdev/import"; import runtime; runtime_network_ready "$2" "$3"', 'probe', str(ROOT), str(self.path), port], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode

    def test_backend_death_leaves_qemu_offline_and_no_stale_proof(self):
        supervisor = self.launch()
        self.until(self.ready)
        self.assertEqual(self.proof(), 0)
        record = self.record(); backend = int(record[2]); qemu = int((self.path/'qemu.pid').read_text())
        record[3] = str(int(record[3])+1)
        (self.path/'network.state').write_text(' '.join(record)+'\n')
        self.assertNotEqual(self.proof(), 0)
        os.kill(backend, signal.SIGKILL)
        self.until(lambda: self.record()[1:2] == ['offline'])
        self.assertIsNone(supervisor.poll()); os.kill(qemu, 0)
        self.assertNotEqual(self.proof(), 0)
        os.kill(qemu, signal.SIGTERM)
        self.assertEqual(supervisor.wait(timeout=5), 143)
        self.assertTrue((self.path/'network.sock').exists(), 'cleanup belongs to proven-terminal caller')

    def test_qemu_exit_codes_keep_qemu_provenance(self):
        for code in (0, 83, 84, 86):
            with self.subTest(code=code):
                supervisor = self.launch(str(code))
                self.assertEqual(supervisor.wait(timeout=8), code)
                self.assertEqual((self.path/'launch.phase').read_text(), 'qemu\n')
                self.assertNotEqual(self.proof(), 0)
                (self.path/'network.sock').unlink()

    def test_qemu_identity_is_bound_to_current_supervisor_and_child(self):
        supervisor = self.launch()
        self.until(self.ready)
        qemu = int((self.path/'qemu.pid').read_text())
        record_file = self.path/'qemu.state'
        original = record_file.read_bytes()

        def query(owner):
            return subprocess.run(['bash', '-c',
                'source "$1/lib/virtdev/import"; import runtime; runtime_qemu_pid "$2" "$3"',
                'probe', str(ROOT), str(self.path), str(owner)], capture_output=True, text=True)

        result = query(supervisor.pid)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, str(qemu)+'\n')
        self.assertNotEqual(query(supervisor.pid+1).returncode, 0)
        for field in (2, 4):
            stale = original.decode().split()
            stale[field] = str(int(stale[field])+1)
            record_file.write_text(' '.join(stale)+'\n')
            self.assertNotEqual(query(supervisor.pid).returncode, 0)
        for suffix in (b'\n', b'\0', b'extra\n'):
            record_file.write_bytes(original+suffix)
            self.assertNotEqual(query(supervisor.pid).returncode, 0)
        record_file.write_bytes(original)
        self.assertEqual(query(supervisor.pid).stdout, str(qemu)+'\n')

    def test_bound_port_fails_before_qemu(self):
        with socket.socket() as listener:
            listener.bind(('127.0.0.1', 0)); listener.listen()
            supervisor = self.launch(port=listener.getsockname()[1])
            self.assertEqual(supervisor.wait(timeout=7), 84)
        self.assertFalse((self.path/'qemu.pid').exists())
        self.assertEqual((self.path/'launch.phase').read_text(), 'shim\n')

    def test_backend_death_before_connection_aborts_start(self):
        supervisor = self.launch(command=[sys.executable, '-c', 'import time; time.sleep(30)'])
        self.until(lambda: self.record()[1:2] == ['listening'])
        os.kill(int(self.record()[2]), signal.SIGKILL)
        self.assertEqual(supervisor.wait(timeout=7), 84)
        self.assertFalse(self.ready())

    def test_existing_socket_is_never_unlinked(self):
        with socket.socket(socket.AF_UNIX) as existing:
            existing.bind(str(self.path/'network.sock')); existing.listen()
            before = (self.path/'network.sock').stat().st_ino
            self.assertEqual(self.launch().wait(timeout=3), 1)
            self.assertEqual((self.path/'network.sock').stat().st_ino, before)

    def test_signal_during_child_registration_reaps_before_terminal_proof(self):
        # DEBUG runs at the real Bash command boundary after a fork and before
        # its PID assignment. Stop there to make the signal interleaving exact.
        gate = self.path/'spawn-gate.bash'
        gate.write_text('''
trap 'if [[ "${BASH_COMMAND}" == "${VIRTDEV_TEST_SPAWN_GATE}" ]]; then
  printf "%s\\n" "$!" > "${VIRTDEV_TEST_SPAWN_PID}"
  kill -STOP "$$"
fi' DEBUG
''')
        for assignment in ('backend_pid=$!', 'qemu_pid=$!'):
            for interruption in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
                with self.subTest(assignment=assignment, signal=interruption):
                    pid_file = self.path/'spawned.pid'
                    env = dict(os.environ, BASH_ENV=str(gate),
                               VIRTDEV_TEST_SPAWN_GATE=assignment,
                               VIRTDEV_TEST_SPAWN_PID=str(pid_file))
                    supervisor = self.launch(env=env)
                    self.until(pid_file.exists)
                    owned_pid = int(pid_file.read_text())
                    owned_fd = os.pidfd_open(owned_pid)
                    try:
                        os.kill(supervisor.pid, interruption)
                        os.kill(supervisor.pid, signal.SIGCONT)
                        self.assertEqual(supervisor.wait(timeout=7), 128+interruption)
                        self.assertFalse(Path(f'/proc/{owned_pid}').exists(),
                                         'stopped proof must follow child reaping')
                        self.assertEqual((self.path/'network.owner').read_bytes(),
                                         (self.path/'network.stopped').read_bytes())
                    finally:
                        if supervisor.poll() is None:
                            os.kill(supervisor.pid, signal.SIGCONT)
                            supervisor.kill(); supervisor.wait()
                        # On a failed assertion, reap/kill only this fixture's
                        # owned survivor; never leave a failed race probe alive.
                        try: signal.pidfd_send_signal(owned_fd, signal.SIGKILL)
                        except ProcessLookupError: pass
                        finally: os.close(owned_fd)
                    pid_file.unlink()
                    (self.path/'network.sock').unlink(missing_ok=True)


    def test_installer_signals_register_and_reap_supervisor_and_bridge(self):
        # Adopt fixture grandchildren only for failure cleanup. Passing cases
        # require the installer/supervisor to reap them before this test does.
        libc = ctypes.CDLL(None, use_errno=True)
        previous = ctypes.c_int()
        self.assertEqual(libc.prctl(37, ctypes.byref(previous), 0, 0, 0), 0)
        self.assertEqual(libc.prctl(36, 1, 0, 0, 0), 0)
        fixtures = self.path/'bin'
        fixtures.mkdir()
        for source, name in [('systemctl', 'systemctl'), ('qemu-img-install', 'qemu-img'),
                             ('qemu-system-x86_64-install', 'qemu-system-x86_64')]:
            shutil.copyfile(ROOT/'tests/fixtures'/source, fixtures/name)
            (fixtures/name).chmod(0o700)
        for name in ('disk.iso', 'code.fd', 'vars.fd', 'progress'):
            (self.path/name).touch()
        key = self.path/'id'
        subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-C', '',
                        '-f', str(key)], check=True, timeout=5)
        gate = self.path/'installer-gate.bash'
        gate.write_text('''
trap 'if [[ "$0" == "${VIRTDEV_TEST_INSTALLER}" && "${BASH_COMMAND}" == "${VIRTDEV_TEST_ASSIGNMENT}" ]]; then
  printf "%s\n" "$!" > "${VIRTDEV_TEST_SPAWN_PID}"
  kill -STOP "$$"
fi' DEBUG
''')
        try:
            for assignment in ('qemu_pid=$!', 'socat_pid=$!'):
                for interruption in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
                    with self.subTest(assignment=assignment, signal=interruption):
                        case = self.path/f'install-{assignment[:5]}-{interruption}'
                        case.mkdir()
                        runtime = case/'store/installation-stage'
                        pid_file = case/'spawned.pid'
                        qemu_file = case/'qemu.pid'
                        for name in ('config', 'run', 'locks'):
                            (case/name).mkdir()
                        env = dict(os.environ, PATH=str(fixtures)+':'+os.environ['PATH'],
                                   BASH_ENV=str(gate), NO_COLOR='1',
                                   VIRTDEV_TEST_INSTALLER=str(PREFIX/'bin/virtdev-install'),
                                   VIRTDEV_TEST_ASSIGNMENT=assignment,
                                   VIRTDEV_TEST_SPAWN_PID=str(pid_file),
                                   VIRTDEV_HOME=str(case/'store'), VIRTDEV_CACHE=str(case/'cache'),
                                   XDG_CONFIG_HOME=str(case/'config'), XDG_RUNTIME_DIR=str(case/'run'),
                                   VIRTDEV_LOCK_DIRECTORY=str(case/'locks'),
                                   VIRTDEV_ISO=str(self.path/'disk.iso'), VIRTDEV_SSH_KEY=str(key),
                                   OVMF_CODE=str(self.path/'code.fd'), OVMF_VARS=str(self.path/'vars.fd'),
                                   VIRTDEV_INSTALL_SOCKET_TIMEOUT='10', VIRTDEV_INSTALL_PROGRESS_TIMEOUT='10',
                                   VIRTDEV_INSTALL_SHUTDOWN_TIMEOUT='2',
                                   QEMU_TEST_MODE='stuck' if assignment.startswith('qemu') else 'progress',
                                   QEMU_PROGRESS_FILE=str(self.path/'progress'),
                                   QEMU_PID_FILE=str(qemu_file), QEMU_TERM_FILE=str(case/'qemu.term'))
                        log = (self.path/f'log-{len(self.logs)}').open('wb')
                        self.logs.append(log)
                        installer = subprocess.Popen([str(PREFIX/'bin/virtdev-install'), 'probe'],
                                                     env=env, stdout=log, stderr=subprocess.STDOUT)
                        self.children.append(installer)
                        owned = {}
                        try:
                            self.until(pid_file.exists)
                            owned[int(pid_file.read_text())] = None
                            self.until(lambda: (runtime/'network.state').exists() and
                                       (runtime/'network.state').read_text().split()[1:2] == ['ready'])
                            self.until(qemu_file.exists)
                            for pid in (int((runtime/'network.owner').read_text().split()[1]),
                                        int((runtime/'network.state').read_text().split()[2]),
                                        int(qemu_file.read_text())):
                                owned[pid] = None
                            for pid in owned:
                                owned[pid] = os.pidfd_open(pid)
                            os.kill(installer.pid, interruption)
                            os.kill(installer.pid, signal.SIGCONT)
                            self.assertEqual(installer.wait(timeout=12), 128+interruption)
                            for pid in owned:
                                self.assertFalse(Path(f'/proc/{pid}').exists(),
                                                 f'cancelled installer left owned process {pid}')
                            self.assertFalse(runtime.exists(), 'reaped failure must remove staging')
                        finally:
                            if installer.poll() is None:
                                os.kill(installer.pid, signal.SIGCONT)
                                installer.terminate()
                                try: installer.wait(timeout=12)
                                except subprocess.TimeoutExpired: installer.kill(); installer.wait()
                            for pid, fd in owned.items():
                                if fd is not None:
                                    try: signal.pidfd_send_signal(fd, signal.SIGKILL)
                                    except ProcessLookupError: pass
                                    finally: os.close(fd)
                            for pid in owned:
                                try: os.waitpid(pid, 0)
                                except ChildProcessError: pass
        finally:
            self.assertEqual(libc.prctl(36, previous.value, 0, 0, 0), 0)

if __name__ == '__main__':
    unittest.main()
