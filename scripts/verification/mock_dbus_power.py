"""Minimal D-Bus 1.0 Unix-socket mock broker for Kindle powerd and LIPC tests."""

from __future__ import annotations

import os
from pathlib import Path
import socket
import struct
import threading
from typing import Callable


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
DEFAULT_PROPERTIES = {
    ("com.lab126.blanket", "getloadStr"): (0, "screensaver"),
    ("com.lab126.powerd", "getstateStr"): (0, "active"),
    ("com.lab126.winmgr", "getepdcModeStr"): (0, "Y8"),
    ("com.lab126.winmgr", "getaccelerometerStr"): (0, "U"),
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


def _push_header_signature(buf: bytearray, signature: str) -> None:
    _pad(buf, 8)
    raw = signature.encode("ascii")
    buf.extend(bytes((8, 1, ord("g"), 0, len(raw))))
    buf.extend(raw)
    buf.append(0)


def encode_reply(reply_serial: int, serial: int) -> bytes:
    buf = bytearray(struct.pack("<BBBBIII", ord("l"), 2, 0, 1, 0, serial, 0))
    _pad(buf, 8)
    buf.extend(bytes((5, 1, ord("u"), 0)))
    buf.extend(struct.pack("<I", reply_serial))
    struct.pack_into("<I", buf, 12, len(buf) - 16)
    _pad(buf, 8)
    return bytes(buf)


def encode_error(reply_serial: int, serial: int, error_name: str) -> bytes:
    buf = bytearray(struct.pack("<BBBBIII", ord("l"), 3, 0, 1, 0, serial, 0))
    _pad(buf, 8)
    buf.extend(bytes((5, 1, ord("u"), 0)))
    buf.extend(struct.pack("<I", reply_serial))
    _push_header_string(buf, 4, ord("s"), error_name)
    struct.pack_into("<I", buf, 12, len(buf) - 16)
    _pad(buf, 8)
    return bytes(buf)


def encode_lipc_str_reply(reply_serial: int, serial: int, status: int, value: str | None) -> bytes:
    body = bytearray(struct.pack("<I", status))
    if value is not None:
        _push_string(body, value)
    buf = bytearray(struct.pack("<BBBBIII", ord("l"), 2, 0, 1, len(body), serial, 0))
    _pad(buf, 8)
    buf.extend(bytes((5, 1, ord("u"), 0)))
    buf.extend(struct.pack("<I", reply_serial))
    _push_header_signature(buf, "us" if value is not None else "u")
    struct.pack_into("<I", buf, 12, len(buf) - 16)
    _pad(buf, 8)
    buf.extend(body)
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


def _read_message(conn: socket.socket) -> tuple[int, str | None, str | None, str | None, bytes]:
    hdr = _recv_exact(conn, 16)
    if hdr[0] != ord("l") or hdr[3] != 1:
        raise ValueError("Expected little-endian D-Bus v1 message")
    body_len, serial, fields_len = struct.unpack_from("<III", hdr, 4)
    header_total = _align(16 + fields_len, 8)
    rest = _recv_exact(conn, header_total - 16 + body_len)
    full = hdr + rest
    pos = 16
    fields_end = 16 + fields_len
    interface = None
    member = None
    destination = None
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
            if code == 2:
                interface = text
            elif code == 3:
                member = text
            elif code == 6:
                destination = text
        elif sig == b"g":
            length = full[pos]
            pos += 1 + length + 1
        elif sig == b"u":
            pos = _align(pos, 4) + 4
        else:
            raise ValueError(f"Unsupported header signature: {sig!r}")
    return serial, destination, interface, member, full[header_total:]


def _peer_pid(conn: socket.socket) -> int:
    try:
        creds = conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i"))
        pid, _, _ = struct.unpack("3i", creds)
        return pid
    except OSError:
        return 0


class MockDbusPowerServer:
    """Thread-backed mock D-Bus daemon serving concurrent observer and LIPC clients."""

    def __init__(
        self,
        socket_path: Path,
        property_handler: Callable[[str, str, int], tuple[int, str | None] | None] | None = None,
    ):
        self.socket_path = Path(socket_path)
        self._property_handler = property_handler
        self._listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._listener.bind(str(self.socket_path))
        os.chmod(self.socket_path, 0o600)
        self._listener.listen(16)
        self._listener.settimeout(0.2)
        self._stop = threading.Event()
        self.subscribed = threading.Event()
        self._lock = threading.Lock()
        self._observer_conn: socket.socket | None = None
        self._clients: list[socket.socket] = []
        self._client_threads: list[threading.Thread] = []
        self._serial = 100
        self.rules: list[str] = []
        self.error: Exception | None = None
        self._thread = threading.Thread(target=self._serve, name="mock-dbus-power", daemon=True)
        self._thread.start()

    @property
    def address(self) -> str:
        return f"unix:path={self.socket_path}"

    def _next_serial(self) -> int:
        with self._lock:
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
                    self._clients.append(conn)
                worker = threading.Thread(
                    target=self._run_client,
                    args=(conn,),
                    name="mock-dbus-client",
                    daemon=True,
                )
                self._client_threads.append(worker)
                worker.start()
        except Exception as exc:
            if not self._stop.is_set():
                self.error = exc

    def _run_client(self, conn: socket.socket) -> None:
        try:
            self._handle_client(conn)
        except (EOFError, BrokenPipeError, ConnectionResetError, OSError):
            pass
        except Exception as exc:
            if not self._stop.is_set():
                self.error = exc
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def _handle_client(self, conn: socket.socket) -> None:
        conn.settimeout(0.2)
        peer_pid = _peer_pid(conn)
        # Wait up to 5s for SASL + Hello
        conn.settimeout(5.0)
        if _recv_exact(conn, 1) != b"\x00":
            raise ValueError("Missing initial NUL credentials byte")
        auth = _recv_crlf(conn)
        if not auth.startswith(b"AUTH EXTERNAL "):
            raise ValueError(f"Unexpected SASL command: {auth!r}")
        conn.sendall(b"OK 0123456789abcdef0123456789abcdef\r\n")
        if _recv_crlf(conn) != b"BEGIN\r\n":
            raise ValueError("Expected SASL BEGIN")

        serial, _, _, member, _ = _read_message(conn)
        if member != "Hello":
            raise ValueError(f"Expected Hello, got {member!r}")
        conn.sendall(encode_reply(serial, self._next_serial()))
        conn.sendall(encode_signal("org.freedesktop.DBus", "NameAcquired", self._next_serial()))

        client_rules: list[str] = []
        conn.settimeout(0.2)
        while not self._stop.is_set():
            try:
                serial, destination, interface, member, body = _read_message(conn)
            except socket.timeout:
                continue
            if member == "AddMatch":
                length = struct.unpack_from("<I", body, 0)[0]
                rule = body[4 : 4 + length].decode("utf-8")
                client_rules.append(rule)
                with self._lock:
                    self.rules.append(rule)
                conn.sendall(encode_reply(serial, self._next_serial()))
                if set(client_rules) == EXPECTED_RULES:
                    with self._lock:
                        self._observer_conn = conn
                    self.subscribed.set()
            elif member and member.startswith("get") and member.endswith("Str"):
                service = destination or interface or ""
                if self._property_handler is not None:
                    result = self._property_handler(service, member, peer_pid)
                else:
                    result = DEFAULT_PROPERTIES.get((service, member))
                if result is None:
                    conn.sendall(
                        encode_error(serial, self._next_serial(), "org.freedesktop.DBus.Error.ServiceUnknown")
                    )
                else:
                    status, value = result
                    conn.sendall(encode_lipc_str_reply(serial, self._next_serial(), status, value))
            else:
                conn.sendall(
                    encode_error(serial, self._next_serial(), "org.freedesktop.DBus.Error.UnknownMethod")
                )

    def emit_signal(self, event: str) -> None:
        member = event.strip().split(" ", 1)[0]
        if not self.subscribed.wait(timeout=5.0):
            raise RuntimeError(f"D-Bus observer did not complete subscription (error={self.error!r})")
        serial = self._next_serial()
        with self._lock:
            if self._observer_conn is None:
                raise RuntimeError("No active D-Bus observer connection")
            self._observer_conn.sendall(encode_signal(POWER_INTERFACE, member, serial))

    def close(self) -> None:
        self._stop.set()
        with self._lock:
            clients = list(self._clients)
            self._clients.clear()
            self._observer_conn = None
        for conn in clients:
            try:
                conn.close()
            except OSError:
                pass
        try:
            self._listener.close()
        except OSError:
            pass
        self._thread.join(timeout=2.0)
        for worker in self._client_threads:
            worker.join(timeout=1.0)
        try:
            self.socket_path.unlink()
        except OSError:
            pass
