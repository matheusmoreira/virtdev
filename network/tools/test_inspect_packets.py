from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import time
import unittest

import inspect_packets as inspect


class InspectionTests(unittest.TestCase):
    def test_public_cli_uses_common_options_and_usage_status(self):
        command = Path(__file__).resolve().parents[2] / "bin/virtdev-inspect"
        for args in (["--unknown"], ["--socket="],
                     ["--socket=/tmp/unused", "--max-bytes=23"],
                     ["--socket=/tmp/unused", "--max-packets=-1"],
                     ["--socket=/tmp/unused", "--max-bytes="],
                     ["--socket=/tmp/unused", "--color=invalid"]):
            with self.subTest(args=args):
                result = subprocess.run([command, *args], capture_output=True, timeout=2)
                self.assertEqual(result.returncode, 64, result.stderr)
        result = subprocess.run([command, "--color=no", "--help"],
                                capture_output=True, timeout=2)
        self.assertEqual(result.returncode, 0)
        self.assertIn(b"virtdev-inspect", result.stdout)
        self.assertNotIn(b"virtdev-inspect-packets", result.stdout)

    def test_public_cli_preserves_dash_prefixed_paths(self):
        command = Path(__file__).resolve().parents[2] / "bin/virtdev-inspect"
        with tempfile.TemporaryDirectory(prefix="virtdev-inspection-") as directory:
            path = Path(directory) / "-capture.sock"
            capture = Path(directory) / "-capture.pcap"
            frame = bytes(12) + b"\x08\x06"
            process = subprocess.Popen(
                [command, f"--socket={path}", "--pcap=-capture.pcap", "--max-packets=1"],
                cwd=directory, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            try:
                start = time.monotonic()
                while not path.exists():
                    self.assertIsNone(process.poll(), "collector rejected a path value")
                    self.assertLess(time.monotonic() - start, 2)
                    time.sleep(0.001)
                with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as sender:
                    sender.connect(str(path))
                    sender.send(inspect.HEADER.pack(b"VDN1", 1, time.monotonic_ns() // 1000,
                                                    0, 0, 0, len(frame)) + frame)
                _, stderr = process.communicate(timeout=2)
                self.assertEqual(process.returncode, 0, stderr)
                self.assertEqual(capture.read_bytes()[40:], frame)
            finally:
                if process.poll() is None:
                    process.kill()
                process.communicate()

    def test_collector_exports_complete_pcap_with_size_cap(self):
        ip = bytearray(40)
        ip[0] = 0x45
        ip[2:4] = (40).to_bytes(2, "big")
        ip[9] = 6
        ip[12:16] = bytes([10, 0, 0, 2])
        ip[16:20] = bytes([127, 0, 0, 1])
        ip[20:24] = struct.pack("!HH", 49152, 443)
        frame = bytes(12) + b"\x08\x00" + ip
        with tempfile.TemporaryDirectory(prefix="virtdev-inspection-") as directory:
            path = Path(directory) / "inspection.sock"
            pcap = Path(directory) / "capture.pcap"
            limit = 24 + 16 + len(frame)
            process = subprocess.Popen(
                [str(Path(__file__).resolve().parents[2] / "bin/virtdev-inspect"),
                 "--color=no", "--socket", str(path),
                 "--pcap", str(pcap), "--max-bytes", str(limit), "--max-packets", "2"],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            try:
                start = time.monotonic()
                while not path.exists():
                    self.assertIsNone(process.poll(), "collector exited before binding")
                    self.assertLess(time.monotonic() - start, 2)
                    time.sleep(0.001)
                with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as sender:
                    sender.connect(str(path))
                    sender.send(b"bad")
                    sender.send(b"x" * 2000)
                    for sequence in (1, 2):
                        header = inspect.HEADER.pack(b"VDN1", sequence, time.monotonic_ns() // 1000,
                                                     5, 0, 1, len(frame))
                        sender.send(header + frame)
                stdout, stderr = process.communicate(timeout=2)
                self.assertEqual(process.returncode, 0, stderr)
                self.assertEqual(stdout.count(b"from-guest denied"), 2)
                self.assertIn(b"TCP 10.0.0.2:49152 -> 127.0.0.1:443", stdout)
                self.assertIn(b"capture-drops=5", stdout)
                self.assertIn(b"short inspection header", stderr)
                self.assertIn(b"oversized inspection", stderr)
                self.assertIn(b"PCAP size limit reached", stderr)
                data = pcap.read_bytes()
                self.assertEqual(len(data), limit)
                self.assertEqual(struct.unpack_from("<IHHIIII", data),
                                 (0xa1b2c3d4, 2, 4, 0, 0, 1514, 1))
                seconds, fraction, captured, original = struct.unpack_from("<IIII", data, 24)
                self.assertLess(abs(seconds - time.time()), 3)
                self.assertLess(fraction, 1_000_000)
                self.assertEqual((captured, original), (len(frame), len(frame)))
                self.assertEqual(data[40:], frame)
                self.assertEqual(pcap.stat().st_mode & 0o777, 0o600)
                self.assertTrue(path.is_socket(), "cleanup belongs to the directory owner")
            finally:
                if process.poll() is None:
                    process.kill()
                process.communicate()

    def test_capture_preserves_existing_files_and_symlinks(self):
        with tempfile.TemporaryDirectory() as directory:
            existing = Path(directory) / "capture"
            link = Path(directory) / "link"
            existing.write_bytes(b"preserve")
            link.symlink_to(existing)
            for path in (existing, link):
                with self.assertRaises(FileExistsError):
                    inspect.Pcap(path, 4096)
            self.assertEqual(existing.read_bytes(), b"preserve")

    def test_malformed_frames_and_records_have_bounded_summary(self):
        for length in range(55):
            inspect.summary(bytes(length))
        for direction, disposition, length in [(2, 0, 0), (1, 1, 0), (0, 4, 0), (0, 0, 2000)]:
            with self.assertRaises(ValueError):
                inspect.decode(inspect.HEADER.pack(b"VDN1", 1, 0, 0, direction, disposition, length))
        # An IPv4 non-initial fragment must never be mislabelled with ports.
        ip = bytearray(24)
        ip[0], ip[3], ip[7], ip[9] = 0x45, 24, 1, 17
        ip[20:24] = bytes([0, 53, 0, 53])
        self.assertEqual(inspect.summary(bytes(12) + b"\x08\x00" + ip), "UDP 0.0.0.0 -> 0.0.0.0")


if __name__ == "__main__":
    unittest.main()
