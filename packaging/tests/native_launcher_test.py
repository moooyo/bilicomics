"""Exercise the static C native Kindle launcher with isolated Linux fixtures."""

import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time
import unittest


ROOT = Path(__file__).resolve().parents[2]
LAUNCHER_SRC = ROOT / "packaging" / "kindle" / "bilicomics_launcher.c"
HOT_PAGES_DIR = ROOT / "third_party" / "kindle-dev-kit" / "c" / "hot_pages"
HOT_PAGES_SRC = HOT_PAGES_DIR / "kindle_hot_pages.c"
LAUNCHER_LIB_DIR = ROOT / "third_party" / "kindle-dev-kit" / "c" / "launcher"
LAUNCHER_LIB_SRC = LAUNCHER_LIB_DIR / "kindle_launcher.c"

FAKE_HELPER = r'''#!/usr/bin/env python3
import os, select, signal, sys, time
from pathlib import Path

env = os.environ
if sys.argv[1:2] == ["--serve-logs"]:
    lock_dir, logs_dir, header = Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4]
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    signal.signal(signal.SIGINT, signal.SIG_IGN)
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    try: os.setsid()
    except OSError: pass
    streams = {}
    for name in ("launcher", "application"):
        lfd = os.open(logs_dir / f"{name}.log", os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_CLOEXEC, 0o600)
        ffd = os.open(lock_dir / f"log-{name}-pipe", os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC)
        streams[name] = [ffd, lfd]
    pid = os.getpid()
    for name in ("launcher", "application"):
        p = lock_dir / f"log-{name}-ready.pending"
        p.write_text(f"{header}:{pid}:ok\n")
        os.replace(p, lock_dir / f"log-{name}-ready")
    while any(v[0] is not None for v in streams.values()):
        rfds = [v[0] for v in streams.values() if v[0] is not None]
        ready, _, _ = select.select(rfds, [], [])
        for name, st in streams.items():
            if st[0] in ready:
                while True:
                    try: chunk = os.read(st[0], 65536)
                    except BlockingIOError: break
                    if not chunk:
                        os.close(st[0]); st[0] = None; break
                    os.write(st[1], chunk)
    for st in streams.values():
        os.close(st[1])
    sys.exit(0)

if sys.argv[1:2] == ["--relay-power-events"]:
    gen = env["BILICOMICS_POWER_RELAY_GENERATION"]
    tok = env["BILICOMICS_POWER_RELAY_TOKEN"]
    leader = env["BILICOMICS_POWER_OBSERVER_LEADER"]
    cwd = Path.cwd()
    cap = cwd / f"observer-startup-capture.{gen}.{tok}.{leader}.pending"
    cap.write_text(env.get("TEST_STARTUP_CAPTURE", "ready:Y8:U:0\n"))
    os.replace(cap, cwd / f"observer-startup-capture.{gen}.{tok}.{leader}")
    suffix = "ok-cover" if env.get("TEST_COVER_SLEEP") == "1" else "ok"
    (cwd / f"observer-settled.{gen}.{tok}.{leader}.{suffix}").mkdir(mode=0o700)
    ctrl = os.fdopen(3, "rb", buffering=0)
    events_in = Path(env["TEST_INJECT_EVENTS"])
    injected_pos = 0
    while True:
        r, _, _ = select.select([3], [], [], 0.02)
        if 3 in r:
            line = ctrl.readline()
            if not line: break
            os.write(1, line)
        if events_in.exists():
            data = events_in.read_bytes()
            if len(data) > injected_pos:
                os.write(1, data[injected_pos:])
                injected_pos = len(data)
    sys.exit(0)

if sys.argv[1:2] == ["--capture-native-display"]:
    os.write(1, env.get("TEST_WAKE_CAPTURE", "ready:Y8:U:0\n").encode())
    sys.exit(0)

if sys.argv[1:2] == ["--warm-app-cache"]:
    ready = Path(sys.argv[5])
    exe = Path(sys.argv[2]) / "app" / "bilicomics"
    p = Path(str(ready) + ".pending")
    p.write_text(f"{exe}\n")
    os.replace(p, ready)
    sys.exit(0)

sys.exit(99)
'''

FAKE_APP = r'''#!/usr/bin/env python3
import os, signal, sys, time
from pathlib import Path

env = os.environ
lock = Path(env["BILICOMICS_LIFECYCLE_DIR"])
gen = env["BILICOMICS_LAUNCH_GENERATION"]
tok = env["BILICOMICS_LAUNCH_TOKEN"]
evlog = Path(env["TEST_APP_LOG"])
quit_gate = Path(env["TEST_APP_QUIT"])

def record(msg):
    with evlog.open("a") as f:
        f.write(msg + "\n")

def handle_lifecycle(sig, _frame):
    req = (lock / "lifecycle-request").read_text().strip()
    parts = req.split(":")
    action = parts[3]
    record(f"sig:{action}")
    if action == "suspend" and (lock / "sleep-cover-request").exists() and env.get("TEST_ACK_COVER") == "1":
        cov = (lock / "sleep-cover-request").read_text()
        (lock / "sleep-cover-ready").write_text(cov)
    (lock / "lifecycle-ack").write_text(req + ":ok\n")

signal.signal(signal.SIGUSR1, handle_lifecycle)
signal.signal(signal.SIGUSR2, handle_lifecycle)

(lock / "lifecycle-ready").write_text(f"{gen}:{tok}\n")
if env.get("TEST_FB_CAP") == "1":
    (lock / "native-output-capability").write_text(f"{gen}:{tok}:{os.getpid()}:framebuffer8\n")
record("started:" + " ".join(sys.argv[1:]))
if env.get("TEST_HOLD") == "1":
    while not quit_gate.exists():
        time.sleep(0.02)
record("exiting")
sys.exit(int(env.get("TEST_APP_EXIT", "0")))
'''


class NativeLauncherTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.build_dir = Path(tempfile.mkdtemp(prefix="bili-native-launcher-bin-"))
        cls.binary = cls.build_dir / "bilicomics-launcher"
        cc = shutil.which("gcc") or shutil.which("cc") or shutil.which("clang")
        if not cc:
            raise RuntimeError("No C compiler available")
        subprocess.run(
            [
                cc, "-O2", "-Wall", "-Wextra", "-Werror",
                "-I", str(HOT_PAGES_DIR),
                "-I", str(LAUNCHER_LIB_DIR),
                "-o", str(cls.binary),
                str(LAUNCHER_SRC), str(HOT_PAGES_SRC), str(LAUNCHER_LIB_SRC),
            ],
            check=True,
        )

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.build_dir, ignore_errors=True)

    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="bili-native-launcher-test-"))
        self.home = self.root / "bilicomics"
        self.bin = self.root / "bin"
        self.lock = self.root / "lock"
        (self.home / "app").mkdir(parents=True)
        (self.home / "data").mkdir(parents=True)
        self.bin.mkdir()
        (self.home / "data" / "device-profile").write_text("scribe\n")
        (self.home / "data" / "device-allowlist").write_text("scribe 5.19.5\n")
        self.fw = self.root / "prettyversion.txt"
        self.fw.write_text("Kindle 5.19.5 (test)\n")
        self.trace_file = self.root / "sys.trace"
        self.app_log = self.root / "app.log"
        self.quit_gate = self.root / "app.quit"
        self.inject_events = self.root / "power.inject"
        self.sb_state = self.root / "sb.state"
        self.sb_state.write_text("start/running, process 123\n")

        self.write_exec(self.home / "app" / "kindle-launcher-helper", FAKE_HELPER)
        self.write_exec(self.home / "app" / "bilicomics", FAKE_APP)
        self.write_exec(self.bin / "status", f'#!/bin/sh\ncat "{self.sb_state}"\n')
        self.write_exec(self.bin / "stop", f'#!/bin/sh\necho "stop:$*" >>"{self.trace_file}"\necho "stop/waiting" >"{self.sb_state}"\necho "stop/waiting"\n')
        self.write_exec(self.bin / "start", f'#!/bin/sh\necho "start:$*" >>"{self.trace_file}"\necho "start/running, process 124" >"{self.sb_state}"\necho "start/running, process 124"\n')
        self.write_exec(self.bin / "xrefresh", f'#!/bin/sh\necho "xrefresh" >>"{self.trace_file}"\n')
        self.write_exec(self.bin / "lipc-get-prop", '#!/bin/sh\necho active\n')

        self.env = {
            **os.environ,
            "PATH": f"{self.bin}:{os.environ.get('PATH', '')}",
            "BILICOMICS_HOME": str(self.home),
            "BILICOMICS_LOCK_DIR": str(self.lock),
            "BILICOMICS_FIRMWARE_FILE": str(self.fw),
            "BILICOMICS_FRAMEBUFFER": "/dev/null",
            "TEST_INJECT_EVENTS": str(self.inject_events),
            "TEST_APP_LOG": str(self.app_log),
            "TEST_APP_QUIT": str(self.quit_gate),
        }

    def tearDown(self):
        shutil.rmtree(self.root, ignore_errors=True)

    def write_exec(self, path, text):
        path.write_text(text)
        path.chmod(0o755)

    def wait_until(self, pred, timeout=5.0):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            if pred():
                return
            time.sleep(0.02)
        self.fail("Timed out waiting for condition")

    def test_preflight_rejects_unapproved_firmware(self):
        self.fw.write_text("Kindle 5.99.0 (unapproved)\n")
        res = subprocess.run([str(self.binary), "--library"], env=self.env, capture_output=True, text=True)
        self.assertEqual(res.returncode, 1)
        self.assertIn("not been accepted", res.stderr)
        self.assertFalse(self.lock.exists())

    def test_foreign_lock_rejected(self):
        self.lock.mkdir(mode=0o700)
        res = subprocess.run([str(self.binary), "--detached"], env=self.env, capture_output=True, text=True)
        self.assertEqual(res.returncode, 1)
        self.assertIn("Another launcher owns", res.stderr)

    def test_library_launch_display_takeover_and_clean_exit(self):
        self.env["TEST_APP_EXIT"] = "7"
        res = subprocess.run([str(self.binary), "--library"], env=self.env, capture_output=True, text=True, timeout=10)
        self.assertEqual(res.returncode, 7, res.stderr)
        self.assertFalse(self.lock.exists())
        self.assertEqual(self.trace_file.read_text().splitlines(), ["stop:statusbar", "start:statusbar", "xrefresh"])
        app_lines = self.app_log.read_text().splitlines()
        self.assertTrue(app_lines[0].startswith("started:--kindle --device scribe --data-dir "))

    def test_sleep_and_wake_lifecycle(self):
        self.env.update(TEST_HOLD="1", TEST_APP_EXIT="0", TEST_FB_CAP="1")
        proc = subprocess.Popen([str(self.binary), "--library"], env=self.env)
        try:
            self.wait_until(lambda: self.app_log.exists() and "started:" in self.app_log.read_text())
            with self.inject_events.open("ab") as f:
                f.write(b"goingToScreenSaver 1\n")
            self.wait_until(lambda: "sig:suspend" in self.app_log.read_text())
            self.wait_until(lambda: self.trace_file.read_text().splitlines() == ["stop:statusbar", "start:statusbar", "xrefresh"])
            with self.inject_events.open("ab") as f:
                f.write(b"outOfScreenSaver 1\nexitingScreenSaver 1\n")
            self.wait_until(lambda: "sig:resume" in self.app_log.read_text())
            self.quit_gate.touch()
            self.assertEqual(proc.wait(timeout=10), 0)
            self.assertFalse(self.lock.exists())
            self.assertEqual(self.trace_file.read_text().splitlines(), [
                "stop:statusbar", "start:statusbar", "xrefresh",
                "stop:statusbar", "start:statusbar", "xrefresh",
            ])
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()

    def test_usb_takeover_and_library_cancellation(self):
        self.env.update(TEST_HOLD="1")
        proc = subprocess.Popen([str(self.binary), "--library"], env=self.env)
        try:
            self.wait_until(lambda: self.app_log.exists() and "started:" in self.app_log.read_text())
            with self.inject_events.open("ab") as f:
                f.write(b"usbConfigured 1\n")
            self.assertEqual(proc.wait(timeout=10), 143)
            self.assertFalse(self.lock.exists())
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()

        proc2 = subprocess.Popen([str(self.binary), "--library"], env=self.env)
        try:
            self.wait_until(lambda: self.lock.exists() and (self.lock / "generation").exists())
            proc2.send_signal(signal.SIGTERM)
            self.assertEqual(proc2.wait(timeout=10), 143)
            self.assertFalse(self.lock.exists())
        finally:
            if proc2.poll() is None:
                proc2.kill()
                proc2.wait()


if __name__ == "__main__":
    unittest.main()
