"""Minimal D-Bus 1.0 Unix-socket mock broker for Kindle powerd observer tests."""

from __future__ import annotations

import os
from pathlib import Path
import socket
import struct
import threading


POWER_INTERFACE = "com.lab126.powerd"
POWER_EVENTS = (
    "goingToScreenSaver",
    "outOfScreenSaver",
    "exitingScreenSaver",
    "wakeupFromSuspend",
    "usbConfigured",
)
EXPECTED_RULES = {
    f"type='signal',interface='{POWER_INTERFACE}',member='{event}'"
    for event in POWER_EVENTS
}


def _align(value: int, boundary: int) -> int:
    return (value + boundary - 1) & ~(boundary - 1)


def _pad(buf: bytearray, boundary: int) -> None:
    target = _align(len(buf), boundary)
    if target > len(buf):
        buf.extend(b"\x00" * (target - len(buf)))


def _push_string(buf: bytearray, text: str) -> None:
    _pad(buf, 4)
    encoded = text.encode("utf-8")
    buf.extend(struct.pack("<I", len(encoded)))
    buf.extend(encoded)
    buf.append(0)


def _push_header_string(buf: bytearray, code: int, type_char: int, value: str) -> None:
    _pad(buf, 8)
    buf.extend(bytes((code, 1, type_char, 0)))
    _push_string(buf, value)


def encode_reply(reply_serial: int, serial: int) -> bytes:
    buf = bytearray(struct.pack("<BBBBIII", ord("l"), 2, 0, 1, 0, serial, 0))
    _pad(buf, 8)
    buf.extend(bytes((5, 1, ord("u"), 0)))
    buf.extend(struct.pack("<I", reply_serial))
    struct.pack_into("<I", buf, 12, len(buf) - 16)
    _pad(buf, 8)
    return bytes(buf)


def encode_signal(interface: str, member: str, serial: int) -> bytes:
    buf = bytearray(struct.pack("<BBBBIII", ord("l"), 4, 0, 1, 0, serial, 0))
    _push_header_string(buf, 1, ord("o"), "/default")
    _push_header_string(buf, 2, ord("s"), interface)
    _push_header_string(buf, 3, ord("s"), member)
    struct.pack_into("<I", buf, 12, len(buf) - 16)
    _pad(buf, 8)
    return bytes(buf)


def _recv_exact(conn: socket.socket, count: int) -> bytes:
    chunks = bytearray()
    while len(chunks) < count:
        part = conn.recv(count - len(chunks))
        if not part:
            raise EOFError("D-Bus client closed connection")
        chunks.extend(part)
    return bytes(chunks)


def _recv_crlf(conn: socket.socket) -> bytes:
    line = bytearray()
    while not line.endswith(b"\r\n"):
        part = conn.recv(1)
        if not part:
            raise EOFError("D-Bus client closed during SASL")
        line.extend(part)
        if len(line) > 512:
            raise ValueError("Oversized SASL line")
    return bytes(line)


def _read_message(conn: socket.socket) -> tuple[int, str | None, bytes]:
    hdr = _recv_exact(conn, 16)
    if hdr[0] != ord("l") or hdr[3] != 1:
        raise ValueError("Expected little-endian D-Bus v1 message")
    body_len, serial, fields_len = struct.unpack_from("<III", hdr, 4)
    header_total = _align(16 + fields_len, 8)
    rest = _recv_exact(conn, header_total - 16 + body_len)
    full = hdr + rest
    pos = 16
    fields_end = 16 + fields_len
    member = None
    while pos < fields_end:
        pos = _align(pos, 8)
        code = full[pos]
        sig_len = full[pos + 1]
        sig = full[pos + 2 : pos + 2 + sig_len]
        pos += 2 + sig_len + 1
        if sig in (b"s", b"o"):
            pos = _align(pos, 4)
            length = struct.unpack_from("<I", full, pos)[0]
            pos += 4
            text = full[pos : pos + length].decode("utf-8")
            pos += length + 1
            if code == 3:
                member = text
        elif sig == b"g":
            length = full[pos]
            pos += 1 + length + 1
        elif sig == b"u":
            pos = _align(pos, 4) + 4
        else:
            raise ValueError(f"Unsupported header signature: {sig!r}")
    return serial, member, full[header_total:]


class MockDbusPowerServer:
    """Thread-backed mock D-Bus daemon serving one observer connection."""

    def __init__(self, socket_path: Path):
        self.socket_path = Path(socket_path)
        self._listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._listener.bind(str(self.socket_path))
        os.chmod(self.socket_path, 0o600)
        self._listener.listen(4)
        self._listener.settimeout(0.2)
        self._stop = threading.Event()
        self.subscribed = threading.Event()
        self._lock = threading.Lock()
        self._conn: socket.socket | None = None
        self._serial = 100
        self.rules: list[str] = []
        self.error: Exception | None = None
        self._thread = threading.Thread(target=self._serve, name="mock-dbus-power", daemon=True)
        self._thread.start()

    @property
    def address(self) -> str:
        return f"unix:path={self.socket_path}"

    def _next_serial(self) -> int:
        self._serial += 1
        return self._serial

    def _serve(self) -> None:
        try:
            while not self._stop.is_set():
                try:
                    conn, _ = self._listener.accept()
                except socket.timeout:
                    continue
                except OSError:
                    return
                with self._lock:
                    self._conn = conn
                self._handle_client(conn)
                return
        except Exception as exc:
            if not self._stop.is_set():
                self.error = exc

    def _handle_client(self, conn: socket.socket) -> None:
        conn.settimeout(5.0)
        if _recv_exact(conn, 1) != b"\x00":
            raise ValueError("Missing initial NUL credentials byte")
        auth = _recv_crlf(conn)
        if not auth.startswith(b"AUTH EXTERNAL "):
            raise ValueError(f"Unexpected SASL command: {auth!r}")
        conn.sendall(b"OK 0123456789abcdef0123456789abcdef\r\n")
        if _recv_crlf(conn) != b"BEGIN\r\n":
            raise ValueError("Expected SASL BEGIN")

        serial, member, _ = _read_message(conn)
        if member != "Hello":
            raise ValueError(f"Expected Hello, got {member!r}")
        conn.sendall(encode_reply(serial, self._next_serial()))
        conn.sendall(encode_signal("org.freedesktop.DBus", "NameAcquired", self._next_serial()))

        for _ in POWER_EVENTS:
            serial, member, body = _read_message(conn)
            if member != "AddMatch":
                raise ValueError(f"Expected AddMatch, got {member!r}")
            length = struct.unpack_from("<I", body, 0)[0]
            rule = body[4 : 4 + length].decode("utf-8")
            self.rules.append(rule)
            conn.sendall(encode_reply(serial, self._next_serial()))

        if set(self.rules) != EXPECTED_RULES:
            raise ValueError(f"Unexpected match rules: {self.rules!r}")
        self.subscribed.set()
        while not self._stop.is_set():
            self._stop.wait(0.05)

    def emit_signal(self, event: str) -> None:
        member = event.strip().split(" ", 1)[0]
        if not self.subscribed.wait(timeout=5.0):
            raise RuntimeError(f"D-Bus observer did not complete subscription (error={self.error!r})")
        with self._lock:
            if self._conn is None:
                raise RuntimeError("No active D-Bus observer connection")
            self._conn.sendall(encode_signal(POWER_INTERFACE, member, self._next_serial()))

    def close(self) -> None:
        self._stop.set()
        with self._lock:
            if self._conn is not None:
                try:
                    self._conn.close()
                except OSError:
                    pass
                self._conn = None
        try:
            self._listener.close()
        except OSError:
            pass
        self._thread.join(timeout=2.0)
        try:
            self.socket_path.unlink()
        except OSError:
            pass
