#!/usr/bin/env python3
"""Exercise BiliComics's unified Kindle device lock wrapper on Linux test-env."""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import device_lock


@unittest.skipUnless(sys.platform.startswith("linux"), "Kindle device lock tests are Linux-only.")
class UnifiedDeviceLockTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory(prefix="bilicomics-device-lock-")
        self.addCleanup(self.tmp.cleanup)
        self.lock_dir = Path(self.tmp.name) / "lockdir"
        self.lock_dir.mkdir(mode=0o700)
        self.lock_file = self.lock_dir / "device.lock"
        fd = os.open(self.lock_file, os.O_CREAT | os.O_WRONLY | os.O_EXCL, 0o600)
        os.close(fd)
        self.uid = os.geteuid()

    def test_resolves_canonical_or_submodule_lock(self) -> None:
        resolved = device_lock.resolve_lock_module_path()
        self.assertIn(resolved, (device_lock.HOST_LOCK_MODULE, device_lock.SUBMODULE_LOCK_MODULE))
        self.assertTrue(resolved.is_file())

    def test_exclusive_lock_blocks_second_process_and_cli_exit_codes(self) -> None:
        cli = Path(__file__).resolve().parent / "device_lock.py"
        with device_lock.operation_lock(lock_path=self.lock_file, expected_uid=self.uid):
            busy = subprocess.run(
                [
                    sys.executable,
                    str(cli),
                    "--lock-path",
                    str(self.lock_file),
                    "--expected-uid",
                    str(self.uid),
                    "--",
                    sys.executable,
                    "-c",
                    "pass",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(busy.returncode, 75, busy.stderr)

        ok = subprocess.run(
            [
                sys.executable,
                str(cli),
                "--lock-path",
                str(self.lock_file),
                "--expected-uid",
                str(self.uid),
                "--",
                sys.executable,
                "-c",
                "print('ok')",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertEqual(ok.stdout.strip(), "ok")

    def test_rejects_wrong_permissions(self) -> None:
        os.chmod(self.lock_file, 0o644)
        with self.assertRaises(device_lock.DeviceLockError):
            with device_lock.operation_lock(lock_path=self.lock_file, expected_uid=self.uid):
                pass


if __name__ == "__main__":
    unittest.main()
