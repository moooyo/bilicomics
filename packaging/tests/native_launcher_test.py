"""Exercise the static C native Kindle launcher with isolated Linux fixtures."""

import os
from pathlib import Path
import shutil
import signal
import socket
import struct
import subprocess
import tempfile
import threading
import time
import unittest


ROOT = Path(__file__).resolve().parents[2]
LAUNCHER_SRC = ROOT / "packaging" / "kindle" / "bilicomics_launcher.c"
DBUS_DIR = ROOT / "third_party" / "kindle-dev-kit" / "c" / "dbus_lipc"
DBUS_SRC = DBUS_DIR / "kindle_dbus.c"
POWER_OBS_SRC = DBUS_DIR / "kindle_power_observer.c"
NATIVE_QUERY_DIR = ROOT / "third_party" / "kindle-dev-kit" / "c" / "native_query"
EVDEV_SRC = NATIVE_QUERY_DIR / "kindle_evdev_probe.c"
NATIVE_QUERY_SRC = NATIVE_QUERY_DIR / "kindle_native_query.c"
SNAPSHOT_SRC = NATIVE_QUERY_DIR / "kindle_startup_snapshot.c"
HOT_PAGES_DIR = ROOT / "third_party" / "kindle-dev-kit" / "c" / "hot_pages"
HOT_PAGES_SRC = HOT_PAGES_DIR / "kindle_hot_pages.c"
LAUNCHER_LIB_DIR = ROOT / "third_party" / "kindle-dev-kit" / "c" / "launcher"
LAUNCHER_LIB_SRC = LAUNCHER_LIB_DIR / "kindle_launcher.c"
DISPLAY_CTL_SRC = LAUNCHER_LIB_DIR / "kindle_display_ctl.c"
COVER_SLEEP_SRC = LAUNCHER_LIB_DIR / "kindle_cover_sleep.c"
SUPERVISOR_SRC = LAUNCHER_LIB_DIR / "kindle_supervisor.c"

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
    if env.get("TEST_FORBID_RELAY") == "1":
        sys.exit(92)
    gen = env["BILICOMICS_POWER_RELAY_GENERATION"]
    tok = env["BILICOMICS_POWER_RELAY_TOKEN"]
    leader = env["BILICOMICS_POWER_OBSERVER_LEADER"]
    cwd = Path.cwd()
    if env.get("TEST_SKIP_OBSERVER_CAPTURE") != "1":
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
    if env.get("TEST_FORBID_HELPER_CAPTURE") == "1":
        sys.exit(91)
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
if (lock / "native-epdc-mode").exists():
    raw_epdc = (lock / "native-epdc-mode").read_bytes()
    assert raw_epdc.endswith(b"\n") and raw_epdc.count(b"\n") == 1, f"bad epdc framing: {raw_epdc!r}"
    record("epdc:" + raw_epdc.decode().strip().split(":")[-1])
if (lock / "native-portrait-orientation").exists():
    raw_port = (lock / "native-portrait-orientation").read_bytes()
    assert raw_port.endswith(b"\n") and raw_port.count(b"\n") == 1, f"bad portrait framing: {raw_port!r}"
    parts = raw_port.decode().strip().split(":")
    record("portrait:" + ":".join(parts[-2:]))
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
                "-DBILICOMICS_NATIVE_LAUNCHER_TEST",
                "-I", str(DBUS_DIR),
                "-I", str(NATIVE_QUERY_DIR),
                "-I", str(HOT_PAGES_DIR),
                "-I", str(LAUNCHER_LIB_DIR),
                "-o", str(cls.binary),
                str(LAUNCHER_SRC), str(DBUS_SRC), str(POWER_OBS_SRC), str(EVDEV_SRC),
                str(NATIVE_QUERY_SRC), str(SNAPSHOT_SRC),
                str(HOT_PAGES_SRC), str(LAUNCHER_LIB_SRC),
                str(DISPLAY_CTL_SRC), str(COVER_SLEEP_SRC), str(SUPERVISOR_SRC),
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
        self.assertTrue(any(line.startswith("started:--kindle --device scribe --data-dir ") for line in app_lines))

    def _start_mock_dbus(self, sock_path: Path, replies: dict[str, str]):
        def pad(buf: bytearray, align: int) -> None:
            rem = len(buf) % align
            if rem:
                buf.extend(b"\x00" * (align - rem))

        def enc_str(buf: bytearray, text: str) -> None:
            raw = text.encode("utf-8")
            pad(buf, 4)
            buf.extend(struct.pack("<I", len(raw)))
            buf.extend(raw + b"\x00")

        def build_reply(serial: int, reply_serial: int, sig: str, body: bytes) -> bytes:
            fbuf = bytearray()
            fields = [(5, "u", reply_serial)]
            if sig:
                fields.append((8, "g", sig))
            for code, ftype, val in fields:
                pad(fbuf, 8)
                fbuf.extend(bytes([code, 1, ord(ftype), 0]))
                if ftype == "u":
                    pad(fbuf, 4)
                    fbuf.extend(struct.pack("<I", val))
                else:
                    b = val.encode("ascii")
                    fbuf.extend(bytes([len(b)]) + b + b"\x00")
            hdr = bytearray(struct.pack("<BBBBIII", ord("l"), 2, 0, 1, len(body), serial, len(fbuf)))
            hdr.extend(fbuf)
            pad(hdr, 8)
            hdr.extend(body)
            return bytes(hdr)

        def build_signal(serial: int, iface: str, member: str) -> bytes:
            fbuf = bytearray()
            for code, ftype, val in ((1, "o", "/default"), (2, "s", iface), (3, "s", member)):
                pad(fbuf, 8)
                fbuf.extend(bytes([code, 1, ord(ftype), 0]))
                enc_str(fbuf, val)
            hdr = bytearray(struct.pack("<BBBBIII", ord("l"), 4, 0, 1, 0, serial, len(fbuf)))
            hdr.extend(fbuf)
            pad(hdr, 8)
            return bytes(hdr)

        def read_exact(rfile, n: int):
            out = bytearray()
            while len(out) < n:
                chunk = rfile.read(n - len(out))
                if not chunk:
                    return None
                out.extend(chunk)
            return bytes(out)

        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(str(sock_path))
        srv.listen(4)
        srv.settimeout(0.5)
        stop = threading.Event()
        conn_lock = threading.Lock()
        active_conns: list[socket.socket] = []
        sig_serial = [500]

        def serve_conn(conn: socket.socket):
            with conn:
                conn.settimeout(0.5)
                rfile = conn.makefile("rb", buffering=0)
                try:
                    if read_exact(rfile, 1) != b"\x00":
                        return
                    if not rfile.readline().startswith(b"AUTH EXTERNAL "):
                        return
                    conn.sendall(b"OK 0123456789abcdef0123456789abcdef\r\n")
                    if rfile.readline() != b"BEGIN\r\n":
                        return
                except OSError:
                    return
                with conn_lock:
                    active_conns.append(conn)
                out_serial = 1
                try:
                    while not stop.is_set():
                        try:
                            hdr = read_exact(rfile, 16)
                        except socket.timeout:
                            continue
                        except OSError:
                            break
                        if not hdr:
                            break
                        _, _, _, _, body_len, serial, fields_len = struct.unpack("<BBBBIII", hdr)
                        padded = (fields_len + 7) & ~7
                        payload = read_exact(rfile, padded + body_len)
                        if payload is None:
                            break
                        pos = 0
                        member = ""
                        while pos < fields_len:
                            pos = (pos + 7) & ~7
                            code = payload[pos]
                            slen = payload[pos + 1]
                            sig = chr(payload[pos + 2])
                            pos += 2 + slen + 1
                            if sig in ("s", "o"):
                                pos = (pos + 3) & ~3
                                n = struct.unpack_from("<I", payload, pos)[0]
                                pos += 4
                                val = payload[pos:pos + n].decode("utf-8")
                                pos += n + 1
                                if code == 3:
                                    member = val
                            elif sig == "u":
                                pos = (pos + 3) & ~3
                                pos += 4
                            elif sig == "g":
                                n = payload[pos]
                                pos += 1 + n + 1
                        out_serial += 1
                        with conn_lock:
                            if member == "Hello":
                                body = bytearray()
                                enc_str(body, ":1.9")
                                conn.sendall(build_reply(out_serial, serial, "s", bytes(body)))
                            elif member == "AddMatch":
                                conn.sendall(build_reply(out_serial, serial, "", b""))
                            else:
                                text = replies.get(member, "")
                                body = bytearray(struct.pack("<I", 0 if member in replies else 1))
                                enc_str(body, text)
                                conn.sendall(build_reply(out_serial, serial, "us", bytes(body)))
                finally:
                    with conn_lock:
                        if conn in active_conns:
                            active_conns.remove(conn)

        def accept_loop():
            while not stop.is_set():
                try:
                    conn, _ = srv.accept()
                except socket.timeout:
                    continue
                except OSError:
                    break
                threading.Thread(target=serve_conn, args=(conn,), daemon=True).start()

        th = threading.Thread(target=accept_loop, daemon=True)
        th.start()

        def send_signals(*members: str) -> None:
            with conn_lock:
                payload = bytearray()
                for m in members:
                    sig_serial[0] += 1
                    payload.extend(build_signal(sig_serial[0], "com.lab126.powerd", m))
                for c in list(active_conns):
                    c.sendall(bytes(payload))

        def close():
            stop.set()
            with conn_lock:
                for c in list(active_conns):
                    try:
                        c.close()
                    except OSError:
                        pass
            try:
                srv.close()
            except OSError:
                pass
            th.join(timeout=2)

        return close, send_signals

    def test_in_process_startup_snapshot_publishes_mode_and_portrait_without_helper_spawn(self):
        dev_dir = self.root / "dev_input"
        sys_dir = self.root / "sys_input"
        dev_dir.mkdir()
        sys_dir.mkdir()
        (dev_dir / "event0").write_text("8 1000000 bma4xy_feature\n")
        sock = self.root / "dbus.sock"
        close_bus, _ = self._start_mock_dbus(sock, {
            "getloadStr": "screensaver langpicker",
            "getstateStr": "active",
            "getepdcModeStr": "Y8INV",
            "getaccelerometerStr": "R",
        })
        try:
            self.env.update(
                BILICOMICS_TEST_DBUS_SOCKET=str(sock),
                BILICOMICS_TEST_DEV_INPUT=str(dev_dir),
                BILICOMICS_TEST_SYSFS_INPUT=str(sys_dir),
                BILICOMICS_TEST_MOCK_EVDEV="1",
                BILICOMICS_TEST_FB_ROTATE="2",
                TEST_SKIP_OBSERVER_CAPTURE="1",
                TEST_FORBID_HELPER_CAPTURE="1",
                TEST_FORBID_RELAY="1",
                TEST_APP_EXIT="0",
            )
            res = subprocess.run([str(self.binary), "--library"], env=self.env, capture_output=True, text=True, timeout=10)
            self.assertEqual(res.returncode, 0, res.stderr)
            lines = self.app_log.read_text().splitlines()
            self.assertIn("epdc:Y8INV", lines)
            self.assertIn("portrait:D:2", lines)
        finally:
            close_bus()

    def test_in_process_startup_snapshot_rejects_inactive_powerd(self):
        dev_dir = self.root / "dev_input"
        sys_dir = self.root / "sys_input"
        dev_dir.mkdir()
        sys_dir.mkdir()
        sock = self.root / "dbus-inactive.sock"
        close_bus, _ = self._start_mock_dbus(sock, {
            "getloadStr": "screensaver",
            "getstateStr": "screenSaver",
            "getepdcModeStr": "Y8",
        })
        try:
            self.env.update(
                BILICOMICS_TEST_DBUS_SOCKET=str(sock),
                BILICOMICS_TEST_DEV_INPUT=str(dev_dir),
                BILICOMICS_TEST_SYSFS_INPUT=str(sys_dir),
                BILICOMICS_TEST_MOCK_EVDEV="1",
                BILICOMICS_TEST_FB_ROTATE="0",
                TEST_SKIP_OBSERVER_CAPTURE="1",
                TEST_FORBID_HELPER_CAPTURE="1",
                TEST_FORBID_RELAY="1",
            )
            res = subprocess.run([str(self.binary), "--library"], env=self.env, capture_output=True, text=True, timeout=10)
            self.assertEqual(res.returncode, 1)
            log_text = (self.home / "data" / "logs" / "launcher.log").read_text()
            self.assertIn("could not be read before startup", log_text)
            self.assertFalse(self.app_log.exists())
        finally:
            close_bus()

    def test_in_process_power_observer_sleep_wake_and_usb_without_relay_helper(self):
        dev_dir = self.root / "dev_input"
        sys_dir = self.root / "sys_input"
        dev_dir.mkdir()
        sys_dir.mkdir()
        (dev_dir / "event0").write_text("8 1000000 bma4xy_feature\n")
        sock = self.root / "dbus-power.sock"
        close_bus, send_signals = self._start_mock_dbus(sock, {
            "getloadStr": "screensaver langpicker",
            "getstateStr": "active",
            "getepdcModeStr": "Y8",
            "getaccelerometerStr": "U",
        })
        self.env.update(
            BILICOMICS_TEST_DBUS_SOCKET=str(sock),
            BILICOMICS_TEST_DEV_INPUT=str(dev_dir),
            BILICOMICS_TEST_SYSFS_INPUT=str(sys_dir),
            BILICOMICS_TEST_MOCK_EVDEV="1",
            BILICOMICS_TEST_FB_ROTATE="0",
            TEST_FORBID_RELAY="1",
            TEST_FORBID_HELPER_CAPTURE="1",
            TEST_HOLD="1",
            TEST_FB_CAP="1",
        )
        proc = subprocess.Popen([str(self.binary), "--library"], env=self.env)
        try:
            self.wait_until(lambda: self.app_log.exists() and "started:" in self.app_log.read_text())
            send_signals("goingToScreenSaver")
            self.wait_until(lambda: "sig:suspend" in self.app_log.read_text())
            self.wait_until(lambda: self.trace_file.read_text().splitlines() == ["stop:statusbar", "start:statusbar", "xrefresh"])
            # Coalesce outOfScreenSaver + exitingScreenSaver in one write.
            send_signals("outOfScreenSaver", "exitingScreenSaver")
            self.wait_until(lambda: "sig:resume" in self.app_log.read_text())
            send_signals("usbConfigured")
            self.assertEqual(proc.wait(timeout=10), 143)
            self.assertFalse(self.lock.exists())
            self.assertEqual(self.trace_file.read_text().splitlines(), [
                "stop:statusbar", "start:statusbar", "xrefresh",
                "stop:statusbar", "start:statusbar", "xrefresh",
            ])
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            close_bus()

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
