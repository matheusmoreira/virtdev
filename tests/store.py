"""End-to-end checks with small real qcow2 images, never a running VM."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
STORE = ROOT / "libexec/virtdev/virtdev-store"


def run(*args, **kw):
    return subprocess.run(args, check=True, stdout=subprocess.PIPE, **kw).stdout


def fill(path, value):
    run("qemu-io", "-f", "qcow2", "-c", f"write -P {value} 0 64k", path)


def read(path, value):
    run("qemu-io", "-f", "qcow2", "-c", f"read -P {value} 0 64k", path)


class Store(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.home = Path(self.tmp.name) / "store with spaces"
        self.home.mkdir()
        self.call("admit", "demo")
        stage = self.home / "installation-stage"
        stage.mkdir()
        (stage / "guest-contract").write_text("ssh-host-identity=1\n")
        (stage / "nvram").write_bytes(b"variables")
        for name in ["system.qcow2", "home.qcow2"]:
            run("qemu-img", "create", "-f", "qcow2", stage / name, "8M")
        fill(stage / "system.qcow2", 33)
        self.call("install", "demo")
        self.vm = self.home / "projects/demo"
        self.key = (self.vm / "ssh-host/host_key.pub").read_bytes()
        self.archive = self.home / "archives/demo"
        self.disk = self.vm / "system.qcow2"

    def call(self, *args, failure=None):
        result = subprocess.run([STORE, self.home, *args], capture_output=True, text=True)
        if failure:
            self.assertNotEqual(result.returncode, 0, args)
            self.assertIn(failure, result.stderr)
        else:
            self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def capture(self, mode="differential"):
        import time
        for _ in range(20):
            result = subprocess.run([STORE, self.home, mode, "demo"], capture_output=True, text=True)
            if "UTC clock" not in result.stderr:
                self.assertEqual(result.returncode, 0, result.stderr)
                return result.stdout.strip()
            time.sleep(0.08)
        self.fail("clock did not advance")

    def test_restore_and_flatten(self):
        a = self.capture()
        fill(self.disk, 44)
        b = self.capture()
        fill(self.vm / "home.qcow2", 55)
        c = self.capture("incremental")
        d = self.capture()
        self.assertEqual(self.call("list", "demo").splitlines(),
                         [a+"\tfull", b+"\t"+a, c+"\t"+b, d+"\t"+a])
        self.call("delete", "demo", a, failure="Required by")
        self.call("restore", "demo", b, "new", failure="already exists")
        self.call("flatten", "demo", b)
        self.call("delete", "demo", d)
        self.call("delete", "demo", a)
        self.call("destroy", "demo")
        self.assertNotIn(a, self.call("list", "demo"))
        self.call("admit", "demo", failure="reserve")
        self.call("restore", "demo", c, "new")
        read(self.disk, 44)
        read(self.vm / "home.qcow2", 55)
        self.call("restore", "demo", b, "replace")
        read(self.vm / "home.qcow2", 0)
        self.assertEqual((self.vm / "ssh-host/host_key.pub").read_bytes(), self.key)
        self.assertEqual((self.vm / "nvram").read_bytes(), b"variables")
        self.call("delete", "demo", c)
        self.call("delete", "demo", b)
        self.call("destroy", "demo")
        self.call("admit", "demo")

    def test_changed_parent(self):
        a = self.capture()
        fill(self.vm / "home.qcow2", 66)
        b = self.capture("incremental")
        fill(self.archive / a / "system.qcow2", 99)
        self.call("restore", "demo", b, "replace", failure="checksum")
        self.call("flatten", "demo", b, failure="checksum")
        self.call("incremental", "demo", failure="checksum")
        read(self.disk, 33)
        self.assertEqual(json.loads((self.archive / b / "point.json").read_text())["parent"], a)

    def test_clone(self):
        self.call("clone", "copy", "demo")
        other = self.home / "projects/copy"
        self.assertNotEqual((other / "ssh-host/host_key.pub").read_bytes(), self.key)
        for file in ["system.qcow2", "home.qcow2", "nvram"]:
            self.assertFalse((other / file).samefile(self.vm / file))
        fill(other / "system.qcow2", 12)
        read(self.disk, 33)
        (self.home / "archives").rename(self.home / "elsewhere")
        (self.home / "archives").mkdir()
        self.call("start", "demo")
        self.call("admit", "new", failure=".id")

    def test_legacy(self):
        marker = self.vm / ".detach.transaction"
        marker.write_text("recovery")
        for operation in ["start", "destroy", "full"]:
            self.call(operation, "demo", failure="legacy")
        self.call("clone", "copy", "demo", failure="legacy")
        self.assertEqual(marker.read_text(), "recovery")
        (self.home / "move.transaction").touch()
        self.call("admit", "another", failure="move.transaction")

    def test_external_or_shared_data(self):
        self.disk.rename(self.vm.parent / "original")
        run("qemu-img", "create", "-f", "qcow2", "-o",
            "data_file=" + str(self.home / "external"), self.disk, "8M")
        self.call("clone", "copy", "demo", failure="dependency")
        self.disk.unlink()
        (self.vm.parent / "original").rename(self.disk)
        os.link(self.vm / "nvram", self.home / "linked")
        self.call("start", "demo", failure="private regular")

    def test_interrupted_exchange(self):
        # Simulate death immediately either side of the publisher's rename.
        stage = self.vm.parent / ".demo.stage"
        pending = self.vm.parent / ".demo.pending"
        for swapped in (False, True):
            run("cp", "-a", self.vm, stage)
            fill(stage / "system.qcow2", 88)
            pending.write_text(json.dumps([[f.stat().st_dev, f.stat().st_ino]
                                           for f in (self.vm, stage)]))
            if swapped:
                run(STORE.with_name("virtdev-publish"), "exchange", stage, self.vm)
            self.call("start", "demo", failure="committed" if swapped else "unchanged")
            self.assertFalse(pending.exists())
            self.assertFalse(stage.exists())
            read(self.disk, 88 if swapped else 33)
            self.call("start", "demo")


if __name__ == "__main__":
    unittest.main()
