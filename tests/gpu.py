"""VFIO host tests. No physical device, privileges or user manager required."""

import contextlib
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import io
import json
import os
from pathlib import Path
import struct
import tempfile
import unittest
from unittest.mock import patch

REPO = Path(__file__).resolve().parents[1]
HELPER = REPO / "libexec/virtdev/virtdev-vfio"
loader = SourceFileLoader("vfio", str(HELPER))
vfio = module_from_spec(spec_from_loader("vfio", loader))
loader.exec_module(vfio)
GPU = "0000:01:00.0"
AUDIO = "0000:01:00.1"
PORT = "0000:00:01.0"


def write(file, text):
    file.parent.mkdir(exist_ok=True, parents=True)
    file.write_text(text)


class Host(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.project = self.root / "store with space/projects/probe"
        self.project.mkdir(parents=True)
        paths = {name: self.root / name for name in ("PCI", "PROC", "MODULES", "VFIO")}
        ctx = patch.multiple(vfio, **paths)
        ctx.start()
        self.addCleanup(ctx.stop)
        self.config = self.root / "config/gpu"
        self.group = self.root / "groups/27"
        self.port = vfio.PCI / PORT
        self.gpu, self.audio = self.port / GPU, self.port / AUDIO
        for dev, ids, kind in [(self.gpu, "10de:1ba1", "030000"),
                               (self.audio, "10de:10f0", "040300"),
                               (self.port, "8086:1901", "060400")]:
            for key, val in zip(("vendor", "device", "subsystem_vendor", "subsystem_device"),
                                (ids + ":1558:67c1").split(":")):
                write(dev / key, f"0x{val}\n")
            write(dev / "class", "0x" + kind)
            write(self.group / "devices" / dev.name, "")
            if dev != self.port:
                (vfio.PCI / dev.name).symlink_to(dev)
                (dev / "iommu_group").symlink_to(self.group)
                (dev / "vfio-pci").mkdir()
                (dev / "driver").symlink_to(dev / "vfio-pci")
        write(self.gpu / "boot_vga", "0")
        write(self.gpu / "reset_method", "bus")
        write(vfio.PCI / "0000:00:02.0/boot_vga", "1")
        write(vfio.PCI / "0000:00:02.0/driver", "")
        write(self.group / "type", "DMA-FQ")
        write(self.group / "reserved_regions", "0xfee00000 0xfeefffff msi\n")
        write(vfio.PROC / "cmdline", "rw intel_iommu=on")
        write(vfio.PROC / "interrupts", "   1: 0 0 IR-IO-APIC 1-edge")
        write(vfio.PROC / "meminfo", "MemAvailable:   26000000 kB\n")
        self.irq = vfio.MODULES / "vfio_iommu_type1/parameters/allow_unsafe_interrupts"
        write(self.irq, "N")
        write(vfio.VFIO / "vfio", "")
        write(vfio.VFIO / "27", "")
        self.policy = self.invoke("template", GPU)
        write(self.config, self.policy)
        self.config.chmod(0o600)

    def invoke(self, action="prepare", argument=None):
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            vfio.main(action, str(self.project), str(argument or self.config))
        return buf.getvalue().strip()

    def test_inventory(self):
        self.assertEqual(json.loads(self.policy)["audio_id"], "10de:10f0:1558:67c1")
        token = self.invoke()
        self.assertTrue(token.startswith(f"{GPU},{AUDIO},27,"))
        self.assertNotIn("group", json.loads(self.policy))
        (self.group / "devices" / PORT).unlink()
        self.assertEqual(self.invoke(), token)
        alternate = self.group.rename(self.group.with_name("123"))
        for dev in (self.gpu, self.audio):
            (dev / "iommu_group").unlink()
            (dev / "iommu_group").symlink_to(alternate)
        self.assertTrue(self.invoke().startswith(f"{GPU},{AUDIO},123,"))
        with self.assertRaisesRegex(ValueError, "changed"):
            vfio.probe("17408," + token)

    def test_policy(self):
        for invalid in [self.policy.replace('probe', 'other'), self.policy.replace('store', 'alias'),
                        self.policy.replace(GPU, GPU + ",romfile=/tmp/x"),
                        self.policy.replace('10de:1ba1', '10de:1ba2'),
                        '{"other":1}', '{"unexpected":"key",' + self.policy[1:],
                        '{"gpu":"bad",' + self.policy[1:], "[]", self.policy + "\x00",
                        self.policy + " " * 4096]:
            write(self.config, invalid)
            with self.assertRaises(ValueError):
                self.invoke()
        write(self.config, self.policy)
        self.config.chmod(0o622)
        with self.assertRaises(ValueError):
            self.invoke()
        self.config.chmod(0o600)
        link = self.root / "link"
        link.symlink_to(self.config)
        with self.assertRaises(OSError):
            self.invoke(argument=link)
        fifo = self.root / "fifo"
        os.mkfifo(fifo)
        with self.assertRaises(ValueError):
            self.invoke(argument=fifo)

    def test_isolation(self):
        for path, value in [(self.gpu / "boot_vga", "1"), (self.audio / "class", "020000"),
                            (self.group / "type", "identity"), (self.gpu / "reset_method", ""),
                            (self.audio / "subsystem_device", "0xaaaa"),
                            (self.group / "reserved_regions", "0x1 0x2 direct"),
                            (self.group / "devices/0000:01:00.2", ""),
                            (self.port / "0000:01:01.0", ""), (self.irq, "Y"),
                            (vfio.MODULES / "vfio/parameters/enable_unsafe_noiommu_mode", "Y"),
                            (vfio.PROC / "interrupts", "1: 0 IO-APIC"),
                            (vfio.PROC / "cmdline", "rw iommu=pt"),
                            (vfio.PROC / "cmdline", "pcie_acs_override=downstream"),
                            (vfio.PROC / "cmdline", "intremap=off")]:
            with self.subTest(path=path, value=value):
                old = path.read_text() if path.exists() else None
                write(path, value)
                with self.assertRaises(ValueError):
                    self.invoke()
                if old is None:
                    path.unlink()
                else:
                    write(path, old)
        (self.gpu / "driver").unlink()
        (self.gpu / "driver").symlink_to(self.gpu / "nouveau")
        (self.gpu / "nouveau").mkdir()
        with self.assertRaisesRegex(ValueError, "nouveau"):
            self.invoke()
        (self.audio / "iommu_group").unlink()
        (self.audio / "iommu_group").symlink_to(self.root)
        with self.assertRaisesRegex(ValueError, "group"):
            self.invoke()
        (vfio.PCI / AUDIO).unlink()
        with self.assertRaises(OSError):
            self.invoke()

    def test_service(self):
        token = "17408," + self.invoke()
        with patch.object(vfio.resource, "getrlimit", return_value=(8388608, 8388608)):
            with self.assertRaisesRegex(ValueError, "MEMLOCK"):
                vfio.probe(token)
        with patch.object(vfio.resource, "getrlimit", return_value=(17408 << 20,) * 2):
            write(vfio.PROC / "meminfo", "MemAvailable: 10 kB")
            with self.assertRaisesRegex(ValueError, "available"):
                vfio.probe(token)
            write(vfio.PROC / "meminfo", "MemAvailable: 21000000 kB")
            with patch.object(vfio, "check_node") as check, patch.object(vfio.subprocess, "run") as run:
                run.return_value.returncode = 0
                run.return_value.stdout = "  host=<str>\n  addr=<str>\n  multifunction=<bool>\n  hotplug=<bool>\n  chassis=<uint8>\n"
                vfio.probe(token)
                check.assert_called_once_with("27")
                self.assertEqual(run.call_count, 2)
                run.return_value.stdout = ""
                with self.assertRaisesRegex(ValueError, "QEMU"):
                    vfio.probe(token)

    def test_group_status(self):
        def ioctl(fd, request, arg=None):
            self.assertFalse(fd.closed)
            if request == 0x3B64:
                return 0
            if request == 0x3B65:
                self.assertEqual(arg, 3)
                return 1
            self.assertEqual(request, 0x3B67)
            self.assertEqual(arg, struct.pack("II", 8, 0))
            arg[:] = struct.pack("II", 8, flags)
            return 0

        with patch.object(vfio.fcntl, "ioctl", side_effect=ioctl):
            for flags in (0, 2, 3):
                with self.assertRaises(ValueError):
                    vfio.check_node("27")
            flags = 1
            vfio.check_node("27")
            with self.assertRaises(OSError):
                vfio.check_node("2")


if __name__ == "__main__":
    unittest.main()
