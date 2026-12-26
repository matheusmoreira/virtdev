"""Exercise the public CLI, transient launch contract and real QMP transport."""

import json
import os
from pathlib import Path
import shutil
import socketserver
import subprocess
import tempfile
import threading
import unittest

REPO = Path(__file__).resolve().parents[1]
DISPLAY = "0000:01:00.0"
AUDIO = "0000:01:00.1"
PAIR = f"{DISPLAY},{AUDIO},27,10de:1ba1:1558:67c1,10de:10f0:1558:67c1,0000:00:01.0,8086:1901:1558:67c1"


class Monitor(socketserver.StreamRequestHandler):
    def handle(self):
        self.wfile.write(b'{"QMP":{}}\n')
        for line in self.rfile:
            msg = json.loads(line)
            mode = self.server.mode
            result = {}
            if msg["execute"] == "query-status":
                result = {"running": True, "status": "running"}
            if msg["execute"] == "qom-list":
                result = [{"name": "type", "type": "str"}]
                if mode != "none":
                    result += [{"name": "vd-gpu-port", "type": "child<pcie-root-port>"},
                               {"name": "vd-gpu-0", "type": "child<vfio-pci>"}]
                    if mode != "partial":
                        result.append({"name": "vd-gpu-1", "type": "child<vfio-pci>"})
            if msg["execute"] == "qom-get":
                args = msg["arguments"]
                if args["property"] == "realized":
                    result = mode != "unrealized"
                else:
                    result = [DISPLAY, AUDIO][int(args["path"][-1])]
                    if mode == "different":
                        result = result.replace("01:", "02:")
                if mode == "unrelated" and msg["id"] == "gpu-0-host":
                    msg["id"] = "stale-reply"
            self.wfile.write(json.dumps({"id": msg["id"], "return": result}).encode() + b"\n")


def script(path, body):
    path.write_text("#!/usr/bin/env bash\nset -euo pipefail\n" + body)
    path.chmod(0o755)


class Launch(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="gpu,")
        self.addCleanup(tmp.cleanup)
        root = self.root = Path(tmp.name)
        bin_dir = root / "bin"
        private = self.private = root / "libexec/virtdev"
        project = self.project = root / "store/projects/probe"
        project.mkdir(parents=True, mode=0o700)
        bin_dir.mkdir()
        private.mkdir(parents=True)
        shutil.copytree(REPO / "lib", root / "lib")
        for command in ("virtdev", "virtdev-gpu", "virtdev-start", "virtdev-status"):
            shutil.copy(REPO / "bin" / command, bin_dir)
        shutil.copy(REPO / "libexec/virtdev/virtdev-netexec", private)
        self.ctl = bin_dir / "virtdev"
        shutil.copy(REPO / "libexec/virtdev/virtdev-store", private)
        (root / "store/.virtdev-store").write_text("v1 " + "1" * 32 + "\n")
        (project / "guest-contract").write_text("ssh-host-identity=1\n")
        subprocess.run(["bash", "-c", 'source "$1"; VIRTDEV_HOME="$2" fixture_identity probe',
                        "_", REPO / "tests/support/store.bash", root / "store"], check=True)
        for name in ("system.qcow2", "home.qcow2"):
            subprocess.run(["qemu-img", "create", "-q", "-f", "qcow2", project / name, "8M"], check=True)
        (project / "nvram").write_bytes(b"variables")
        (root / "firmware").touch()
        (root / "state").write_text("inactive\n")
        self.monitor = socketserver.UnixStreamServer(str(root / "peer"), Monitor)
        self.monitor.mode = "attached"
        self.addCleanup(self.monitor.server_close)
        thread = threading.Thread(target=self.monitor.serve_forever, args=(0.01,), daemon=True)
        thread.start()
        self.addCleanup(self.monitor.shutdown)
        pid = os.getpid()
        ticks = Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()[19]
        self.env = dict(os.environ, PATH=f"{bin_dir}:/usr/bin", HOME=str(root),
                        VIRTDEV_LOCK_DIRECTORY=str(root / "locks"), VIRTDEV_VM_MEMORY="16384",
                        XDG_CONFIG_HOME=str(root / "config"), VIRTDEV_HOME=str(root / "store"),
                        OVMF_CODE=str(root / "firmware"), PROJECT=str(project),
                        LIVE_PID=str(pid), TICKS=ticks, PAIR=PAIR, NO_COLOR="1")
        script(bin_dir / "ss", "exit 0")
        script(bin_dir / "loginctl", "echo yes")
        script(bin_dir / "systemctl", """
case " $* " in
    *" stop "*) echo inactive > "$HOME/state"; touch "$HOME/stopped" ;;
    *" --property=Description "*) cat "$HOME/description" ;;
    *" --property=ActiveState "*) cat "$HOME/state" ;;
    *" --property=ExecMainStatus "*) cat "$HOME/exit-status" ;;
    *" --property=ExecMainPID "*) echo "$LIVE_PID" ;;
esac
""")
        script(private / "virtdev-vfio", """
echo "$*" >> "$HOME/checks"
case "$1" in
    prepare) echo "$PAIR" ;;
    probe) [[ "$2" == "17408,$PAIR" && ! -e "$HOME/reject" ]] ;;
    *) exit 9 ;;
esac
""")
        script(bin_dir / "systemd-run", """
if [[ " $* " == *" --collect "* ]]; then
    [[ " $* " == *" --property=LimitMEMLOCK=17408M "* ]]
    exec "$HOME/libexec/virtdev/virtdev-vfio" probe "${!#}"
fi
printf '%s\\0' "$@" > "$HOME/args"
for arg in "$@"; do
    if [[ "$arg" == --description=* ]]; then echo "${arg#*=}" > "$HOME/description"; fi
done
if [[ -f "$HOME/exit-status" ]]; then
    echo failed > "$HOME/state"
    cat "$HOME/phase" > "$PROJECT/launch.phase"
    exit 0
fi
echo active > "$HOME/state"
echo qemu > "$PROJECT/launch.phase"
echo "v1 ready $LIVE_PID $TICKS 2222" > "$PROJECT/network.state"
echo "v1 $LIVE_PID $TICKS $LIVE_PID $TICKS" > "$PROJECT/qemu.state"
ln "$HOME/peer" "$PROJECT/qmp.sock"
""")

    def invoke(self, *args, code=0):
        result = subprocess.run([self.ctl, *args], capture_output=True, text=True,
                                env=self.env, timeout=12)
        self.assertEqual(result.returncode, code, result.stderr)
        return result.stdout.strip()

    def test_gpu_launch_and_live_status(self):
        self.assertEqual(self.invoke("gpu", "status", "probe"), "stopped")
        self.assertIn("group=27 memlock_mib=17408", self.invoke("gpu", "check", "probe"))
        self.invoke("start", "probe", "--gpu", "--zone", "none")
        argv = (self.root / "args").read_bytes().decode().split("\0")
        self.assertIn("--property=LimitMEMLOCK=17408M", argv)
        self.assertEqual(argv[argv.index("--gpu") + 1], "17408," + PAIR)
        self.assertEqual(argv[argv.index("-display") + 1], "none")
        self.assertEqual(argv[argv.index("-vga") + 1], "std")
        self.assertIn("pcie-root-port,id=vd-gpu-port,bus=pcie.0,chassis=1,hotplug=off", argv)
        self.assertEqual([a for a in argv if a.startswith("vfio-pci,")], [
            "vfio-pci,host=0000:01:00.0,bus=vd-gpu-port,addr=0.0,multifunction=on,id=vd-gpu-0",
            "vfio-pci,host=0000:01:00.1,bus=vd-gpu-port,addr=0.1,id=vd-gpu-1"])
        self.assertEqual((self.project / "port").read_text(), "2222\n")
        (self.private / "virtdev-vfio").unlink()
        alias = self.root / ("a" * 120)
        alias.symlink_to(self.root / "store")
        self.env["VIRTDEV_HOME"] = str(alias)
        self.assertEqual(self.invoke("gpu", "status", "probe"), "attached")
        self.assertEqual(self.invoke("status", "probe"), "running")
        for mode in ("partial", "unrealized", "unrelated"):
            self.monitor.mode = mode
            self.assertEqual(self.invoke("gpu", "status", "probe", code=1), "unknown")
        self.monitor.mode = "attached"
        (self.project / "qemu.state").write_text("v1 1 1 1 1\n")
        self.assertEqual(self.invoke("gpu", "status", "probe", code=1), "unknown")

    def test_wrong_device_fails_before_publication(self):
        self.monitor.mode = "different"
        self.invoke("start", "--gpu", "probe", code=26)
        self.assertFalse((self.project / "port").exists())
        self.assertTrue((self.root / "stopped").exists())

    def test_no_fallback_or_implicit_gpu(self):
        port = self.project / "port"
        port.write_text("3333\n")
        (self.root / "reject").touch()
        self.invoke("start", "probe", "--gpu", code=25)
        self.assertEqual(port.read_text(), "3333\n")
        self.assertFalse((self.root / "args").exists())
        self.invoke("start", "probe", "--gpu=0000:01:00.0", code=64)
        self.invoke("gpu", "check", "maintenance", code=3)
        self.monitor.mode = "none"
        (self.private / "virtdev-vfio").unlink()
        self.invoke("start", "probe")
        argv = (self.root / "args").read_bytes()
        for item in (b"--gpu", b"vfio-pci", b"LimitMEMLOCK", b"-vga"):
            self.assertNotIn(item, argv)
        self.assertEqual(self.invoke("gpu", "status", "probe"), "none")

    def test_service_failure_distinguished_from_qemu_exit(self):
        (self.root / "exit-status").write_text("88\n")
        for phase, code in (("shim", 25), ("qemu", 12)):
            (self.root / "phase").write_text(phase + "\n")
            self.invoke("start", "probe", "--gpu", code=code)
            self.assertFalse((self.project / "port").exists())

    def test_supervisor_rechecks_before_children(self):
        (self.root / "reject").touch()
        script(self.private / "virtdev-net", 'touch "$HOME/backend-started"')
        result = subprocess.run([self.private / "virtdev-netexec", "--runtime-dir", self.project,
                                 "--gpu", "17408," + PAIR, "--", "/usr/bin/true"],
                                capture_output=True, env=self.env, timeout=10)
        self.assertEqual(result.returncode, 88, result.stderr)
        self.assertIn("probe 17408," + PAIR, (self.root / "checks").read_text())
        self.assertFalse((self.root / "backend-started").exists())


if __name__ == "__main__":
    unittest.main()
