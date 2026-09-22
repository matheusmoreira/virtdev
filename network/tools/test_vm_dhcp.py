"""Compile the real guest DHCP receiver against deterministic reply regressions."""
from pathlib import Path
import os
import shlex
import subprocess
import tempfile
import unittest


class GuestDhcpTest(unittest.TestCase):
    def test_reply_validation_and_applied_lease(self):
        with tempfile.TemporaryDirectory(prefix='virtdev-dhcp-test-') as directory:
            executable = Path(directory) / 'dhcp-test'
            source = Path(__file__).with_suffix('.c')
            subprocess.run([*shlex.split(os.environ.get('CC', 'cc')), '-std=c11',
                            '-Wall', '-Wextra', '-Werror', '-O1', '-o', str(executable),
                            str(source)], check=True, timeout=30)
            subprocess.run([str(executable)], check=True, timeout=5)


if __name__ == '__main__':
    unittest.main()
