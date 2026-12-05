#!/usr/bin/env python3
"""Unified physical Kindle device lock entrypoint for BiliComics.

Delegates non-blocking production acquisitions on `test-env` to the host
canonical module (`/usr/local/lib/kindle-physical/device_lock.py`) when present,
and uses the pinned `third_party/kindle-dev-kit/tools/device_lock.py` (locking
the same `/var/lib/kindle-physical/device.lock` kernel `flock(2)` file) for
cancellable `--wait`, custom lock paths/UIDs in tests, and CLI invocation.
"""

from __future__ import annotations

from contextlib import contextmanager
import importlib.util
from pathlib import Path
import sys
from types import ModuleType

HOST_LOCK_MODULE = Path("/usr/local/lib/kindle-physical/device_lock.py")
SUBMODULE_LOCK_MODULE = (
    Path(__file__).resolve().parents[2]
    / "third_party"
    / "kindle-dev-kit"
    / "tools"
    / "device_lock.py"
)


def _load_module(name: str, path: Path) -> ModuleType:
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise ImportError(f"Unable to load device lock module from {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


_kit = _load_module("_kindle_dev_kit_device_lock", SUBMODULE_LOCK_MODULE)
_host = (
    _load_module("_host_kindle_physical_device_lock", HOST_LOCK_MODULE)
    if HOST_LOCK_MODULE.is_file()
    else None
)

DEFAULT_LOCK_PATH = _kit.DEFAULT_LOCK_PATH
DeviceBusy = _kit.DeviceBusy
DeviceLockError = _kit.DeviceLockError


def resolve_lock_module_path() -> Path:
    """Return the preferred device_lock.py path on this host."""
    return HOST_LOCK_MODULE if HOST_LOCK_MODULE.is_file() else SUBMODULE_LOCK_MODULE


@contextmanager
def operation_lock(
    *,
    lock_path: Path = DEFAULT_LOCK_PATH,
    expected_uid: int = 0,
    wait: bool = False,
):
    """Acquire the exclusive physical Kindle lock for one continuous operation batch."""
    if (
        _host is not None
        and not wait
        and lock_path == DEFAULT_LOCK_PATH
        and expected_uid == 0
    ):
        try:
            with _host.operation_lock():
                yield
                return
        except _host.DeviceBusy as exc:
            raise DeviceBusy(str(exc)) from None
        except _host.DeviceLockError as exc:
            raise DeviceLockError(str(exc)) from exc
    with _kit.operation_lock(lock_path=lock_path, expected_uid=expected_uid, wait=wait):
        yield


def main(argv: list[str] | None = None) -> int:
    return _kit.main(argv)


__all__ = [
    "DEFAULT_LOCK_PATH",
    "DeviceBusy",
    "DeviceLockError",
    "HOST_LOCK_MODULE",
    "SUBMODULE_LOCK_MODULE",
    "main",
    "operation_lock",
    "resolve_lock_module_path",
]

if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
