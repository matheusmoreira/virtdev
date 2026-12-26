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

    def call(self, *args, failure=None, **env):
        result = subprocess.run([STORE, self.home, *args], capture_output=True, text=True,
                                env={**os.environ, **env})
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

    def cli(self, *args, ok=True, status=None, **env):
        path = self.home / "bin"
        if not path.exists():
            path.mkdir()
            (path / "systemctl").symlink_to(ROOT / "tests/fixtures/systemctl")
        options = dict(os.environ, VIRTDEV_HOME=str(self.home), PATH=f"{path}:{os.environ['PATH']}")
        options.update(env)
        result = subprocess.run([ROOT / "bin/virtdev", *args], capture_output=True, text=True, env=options)
        if status is not None:
            self.assertEqual(result.returncode, status, (args, result.stderr))
            return result.stderr
        self.assertEqual(result.returncode == 0, ok, (args, result.returncode, result.stderr))
        return result.stdout.strip()

    def test_commands(self):
        for args in [("backup",), ("backup", "--list", "demo", "today"),
                     ("restore", "demo"), ("restore", "demo", ""),
                     ("backup", "--full", "--incremental", "demo"),
                     ("backup", "--flatten", "demo"), ("clone", "demo", "maintenance")]:
            self.cli(*args, ok=False)
        for state in ("active", "activating", "deactivating", "unknown"):
            self.cli("backup", "demo", SYSTEMCTL_ACTIVE_STATE=state, ok=False)
        self.assertFalse(self.archive.exists())
        self.cli("clone", "demo", "clone")
        cloned = self.home / "projects/clone"
        self.assertNotEqual(self.key, (cloned / "ssh-host/host_key.pub").read_bytes())
        self.cli("clone", "demo", "clone", ok=False)
        self.cli("backup", "--full", "clone")
        date = self.cli("backup", "--differential", "demo")
        self.assertEqual(self.cli("backup", "--list", "demo"), date + "\tfull")
        self.cli("restore", "demo", date, ok=False)
        fill(self.disk, 77)
        self.cli("restore", "--replace", "demo", date, SYSTEMCTL_UNREACHABLE="1", ok=False)
        read(self.disk, 77)
        self.cli("restore", "--replace", "demo", date)
        read(self.disk, 33)
        self.cli("destroy", "--yes", "demo")
        self.cli("clone", "clone", "demo", ok=False)
        self.assertEqual(self.cli("backup", "--list", "demo"), date + "\tfull")
        self.cli("restore", "demo", date)
        self.assertEqual(self.key, (self.vm / "ssh-host/host_key.pub").read_bytes())
        self.cli("backup", "--delete", "demo", date)
        self.assertEqual(self.cli("backup", "--list", "demo"), "")

    def test_unit_ownership_and_live_port(self):
        import shutil
        other = self.home.parent / "other"
        alternate = self.home.parent / "alias"
        alternate.symlink_to(self.home)
        (self.vm / "port").write_text("2222\n")
        ticks = Path("/proc/self/stat").read_text().split()[21]
        state = self.vm / "network.state"
        state.write_text(f"v1 ready {os.getpid()} {ticks} 2222\n")
        shutil.copytree(self.home, other)
        active = self.home.parent / "state"
        marker = self.home.parent / "stopped"
        for owner, secondary in ((self.home, other), (other, self.home)):
            active.write_text("active\n")
            env = dict(SYSTEMCTL_STATE_FILE=str(active), SYSTEMCTL_STOP_FILE=str(marker),
                       SYSTEMCTL_HOME=str(owner), VIRTDEV_HOME=str(secondary))
            self.cli("stop", "demo", ok=False, **env)
            self.assertFalse(marker.exists())
            self.assertTrue((secondary / "projects/demo/port").is_file())
            self.cli("port", "demo", ok=False, **env)
            self.assertEqual(self.cli("status", "demo", **env), "unknown")
            self.assertNotIn("2222", self.cli("list", **env))
            env["VIRTDEV_HOME"] = str(alternate if owner == self.home else owner)
            self.assertEqual(self.cli("port", "demo", **env), "2222")
            row = self.cli("list", SYSTEMCTL_SLICE="virtdevnet-wan.slice", **env).splitlines()[-1]
            self.assertEqual(row.split(), ["demo", "2222", "running", "wan"])
            (owner / "projects/demo/port").write_text("2223\n")
            self.assertEqual(self.cli("status", "demo", **env), "running-offline")
            self.cli("port", "demo", ok=False, **env)
            self.assertNotIn("2223", self.cli("list", **env))
            self.cli("stop", "demo", **env)
            self.assertTrue(marker.exists())
            marker.unlink()
            if owner == self.home:
                (self.vm / "port").write_text("2222\n")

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

    def test_chain_limit_precedes_disk_reads(self):
        # Only metadata is present. Walking 32 dates is enough to reject
        # an extension. Restoring the same branch must reach disk validation.
        date = self.capture()
        base = self.archive / date
        point = json.loads((base / "point.json").read_text())
        for i in range(32):
            current = f"2001-01-01/00-00-{i:02}"
            point.update(date=current, parent=point["date"] if i else None,
                         parent_id=point["id"] if i else None, id=f"{i:032x}")
            dest = self.archive / current
            dest.mkdir(parents=True)
            (dest / "point.json").write_text(json.dumps(point))
        # Keep the genuine capture outside this synthetic history.
        base.rename(self.home / "saved")
        self.call("incremental", "demo", failure="Chain limit")
        self.call("restore", "demo", current, "replace", failure="Unexpected archive members")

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
        fill(self.vm / "home.qcow2", 65)
        self.call("clone", "copy", "demo")
        other = self.home / "projects/copy"
        self.assertNotEqual((other / "ssh-host/host_key.pub").read_bytes(), self.key)
        for file in ["system.qcow2", "home.qcow2", "nvram"]:
            self.assertFalse((other / file).samefile(self.vm / file))
        for disk in ["system.qcow2", "home.qcow2"]:
            info = json.loads(run("qemu-img", "info", "--output=json", other / disk))
            self.assertEqual(info["virtual-size"], 8 * 1024**2)
        read(other / "system.qcow2", 33)
        read(other / "home.qcow2", 65)
        self.assertEqual((other / "nvram").read_bytes(), b"variables")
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
        (self.home / "move.transaction.tmp.99").touch()
        self.call("admit", "another", failure="move.transaction.tmp.99")
        (self.home / "move.transaction.tmp.99").unlink()
        (self.home / "move.transaction").touch()
        self.call("admit", "another", failure="move.transaction")

    def test_protect_unrecognized_data(self):
        date = self.capture()
        original = self.vm / "ssh-host/recovery"
        original.write_bytes(b"keep")
        for operation in [("destroy", "demo"), ("restore", "demo", date, "replace"),
                          ("nuke-check", "all")]:
            self.call(*operation, failure="Preserve")
            self.assertEqual(original.read_bytes(), b"keep")
        original.unlink()
        (self.archive / date / "nvram").unlink()
        (self.archive / date / "nvram").mkdir()
        self.call("delete", "demo", date, failure="private regular")
        self.call("nuke-check", "all", failure="private regular")

    def test_commented_key_is_incompatible(self):
        keys = self.vm / "ssh-host"
        (keys / "host_key").unlink()
        run("ssh-keygen", "-qt", "ed25519", "-N", "", "-C", "demo@host", "-f", keys / "host_key")
        public = run("ssh-keygen", "-y", "-f", keys / "host_key")
        (keys / "host_key.pub").write_bytes(public)
        (keys / "known_hosts").write_bytes(b"virtdev-demo " + public)
        self.call("start", "demo", failure="identity mismatch")

    def test_identity_and_disk_size(self):
        import hashlib
        date = self.capture()
        point = self.archive / date / "point.json"
        record = json.loads(point.read_text())
        record["sizes"]["home.qcow2"] += 512
        point.write_text(json.dumps(record))
        self.call("restore", "demo", date, "replace", failure="Wrong virtual size")
        record["sizes"]["home.qcow2"] -= 512
        alias = "ssh-host/known_hosts"
        wrong = b"virtdev-other " + self.key
        (self.archive / date / alias).write_bytes(wrong)
        record["sha256"][alias] = hashlib.sha256(wrong).hexdigest()
        point.write_text(json.dumps(record))
        self.call("restore", "demo", date, "replace", failure="identity mismatch")
        self.call("start", "demo")
        (self.vm / alias).write_bytes(wrong)
        result = subprocess.run([STORE, self.home, "start", "demo"], capture_output=True)
        self.assertEqual(result.returncode, 103, result.stderr)

    def test_external_or_shared_data(self):
        self.disk.rename(self.vm.parent / "original")
        run("qemu-img", "create", "-f", "qcow2", "-o",
            "data_file=" + str(self.home / "external"), self.disk, "8M")
        self.call("clone", "copy", "demo", failure="dependency")
        self.disk.unlink()
        (self.vm.parent / "original").rename(self.disk)
        os.link(self.vm / "nvram", self.home / "linked")
        self.call("start", "demo", failure="private regular")

    def fault(self, source):
        library = self.home.parent / (source + ".so")
        run("cc", "-shared", "-fPIC", "-o", library, ROOT / f"tests/support/publish-{source}.c")
        return str(library)

    def test_start_reconciles_absent_vm(self):
        self.call("destroy", "demo", failure="Publication uncertain", LD_PRELOAD=self.fault("sync-fail"))
        firmware = self.home.parent / "code.fd"
        firmware.touch()
        self.assertIn("committed", self.cli("start", "demo", status=106, OVMF_CODE=str(firmware)))
        self.assertFalse((self.vm.parent / ".demo.pending").exists())
        self.assertFalse((self.vm.parent / ".demo.stage").exists())

    def test_interrupted_destroy(self):
        date = self.capture()
        self.call("destroy", "demo", failure="Publication uncertain", LD_PRELOAD=self.fault("sync-fail"))
        self.assertFalse(self.vm.exists())
        self.assertTrue((self.vm.parent / ".demo.stage").is_dir())
        self.assertIn("committed", self.cli("destroy", "--yes", "demo", status=106))
        self.assertFalse((self.vm.parent / ".demo.pending").exists())
        self.assertFalse((self.vm.parent / ".demo.stage").exists())
        self.cli("restore", "demo", date)
        read(self.disk, 33)

    def test_storage_status(self):
        for args in [("clone", "missing", "new"), ("backup", "missing")]:
            self.cli(*args, status=3)
        self.cli("restore", "demo", "invalid", status=1)
        date = self.capture()
        self.cli("restore", "--replace", "demo", date, status=106,
                 LD_PRELOAD=self.fault("sync-fail"))
        self.assertIn("committed", self.cli("backup", "demo", status=106))
        (self.vm / "guest-contract").unlink()
        self.cli("clone", "demo", "new", status=104)
        self.cli("backup", "demo", status=104)

    def test_unfinished_staging(self):
        draft = self.vm.parent / ".demo.draft"
        draft.write_bytes(b"[")
        self.assertIn(str(draft), self.cli("destroy", "--yes", "demo", status=106))
        self.assertEqual(draft.read_bytes(), b"[")
        self.assertTrue(self.vm.exists())
        draft.unlink()

        day = self.archive / "2026-01-01"
        day.mkdir(parents=True)
        stage = day / ".01-02-03.stage"
        draft = day / ".01-02-03.draft"
        stage.mkdir()
        draft.write_bytes(b"[")
        self.assertIn(str(stage), self.cli("backup", "--list", "demo", status=106))
        stage.rmdir()
        self.assertIn(str(draft), self.cli("backup", "demo", status=106))
        self.assertEqual(draft.read_bytes(), b"[")

    def test_short_journal_write(self):
        import resource

        def limit_writes():
            resource.setrlimit(resource.RLIMIT_FSIZE, (8, 8))

        # The disk operation must not start when the journal cannot fit.
        result = subprocess.run([STORE, self.home, "destroy", "demo"], capture_output=True,
                                preexec_fn=limit_writes)
        self.assertNotEqual(result.returncode, 0)
        for suffix in ["draft", "pending", "stage"]:
            self.assertFalse((self.vm.parent / f".demo.{suffix}").exists())
        self.call("start", "demo")
        read(self.disk, 33)

    def test_ambiguous_recovery(self):
        date = self.capture()
        fill(self.disk, 77)
        self.call("restore", "demo", date, "replace", failure="Publication uncertain",
                  LD_PRELOAD=self.fault("sync-fail"))
        displaced = self.vm.parent / ".demo.stage"
        journal = self.vm.parent / ".demo.pending"
        original = self.vm.parent / "original"
        displaced.rename(original)
        displaced.mkdir()
        before = journal.read_bytes()
        self.call("start", "demo", failure="Ambiguous publication")
        self.assertEqual(journal.read_bytes(), before)
        self.assertTrue(displaced.is_dir())
        read(original / "system.qcow2", 77)
        read(self.disk, 33)

    def test_interrupted_restore(self):
        date = self.capture()
        fill(self.disk, 88)
        for fault, outcome, expected in [("pre-sync-fail", "unchanged", 88),
                                         ("sync-fail", "committed", 33)]:
            self.call("restore", "demo", date, "replace", failure="Publication uncertain",
                      LD_PRELOAD=self.fault(fault))
            for suffix in ["stage", "pending"]:
                self.assertTrue((self.vm.parent / f".demo.{suffix}").exists())
            self.call("start", "demo", failure=outcome)
            read(self.disk, expected)
            self.call("start", "demo")
            for suffix in ["stage", "pending"]:
                self.assertFalse((self.vm.parent / f".demo.{suffix}").exists())

    def test_interrupted_flatten_and_delete(self):
        parent = self.capture()
        fill(self.disk, 44)
        child = self.capture("incremental")
        marker = self.home.parent / "exchanged"
        self.call("flatten", "demo", child, failure="Publication uncertain",
                  LD_PRELOAD=self.fault("exchange-then-exit"),
                  TRANSFER_EXIT_AFTER_EXCHANGE_TARGET=str(self.archive / child),
                  TRANSFER_EXIT_AFTER_EXCHANGE_MARKER=str(marker))
        self.assertTrue(marker.exists())
        # The first delete only reconciles the displaced delta. It can still
        # depend on the requested parent until cleanup finishes.
        self.call("delete", "demo", parent, failure="committed")
        self.assertTrue((self.archive / parent).exists())
        self.call("delete", "demo", parent)
        self.call("restore", "demo", child, "replace")
        read(self.disk, 44)
        self.call("destroy", "demo")
        self.call("delete", "demo", child, failure="Publication uncertain",
                  LD_PRELOAD=self.fault("sync-fail"))
        # Simulate an interrupted cleanup after the leaf left the inventory.
        date = self.archive / child
        (date.with_name("." + date.name + ".stage") / "nvram").unlink()
        self.call("admit", "demo", failure="committed")
        self.call("admit", "demo")


if __name__ == "__main__":
    unittest.main()
