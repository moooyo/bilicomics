"""Thin delegate to `third_party/kindle-dev-kit/tools/emulator/mock_dbus_power.py`."""

from __future__ import annotations

import importlib.util
from pathlib import Path
from types import ModuleType

_TARGET = (
    Path(__file__).resolve().parents[2]
    / "third_party"
    / "kindle-dev-kit"
    / "tools"
    / "emulator"
    / "mock_dbus_power.py"
)


def _load_target() -> ModuleType:
    spec = importlib.util.spec_from_file_location("_kindle_dev_kit_mock_dbus_power", _TARGET)
    if spec is None or spec.loader is None:
        raise ImportError(f"Unable to load mock_dbus_power module from {_TARGET}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


_impl = _load_target()

POWER_INTERFACE = _impl.POWER_INTERFACE
POWER_EVENTS = _impl.POWER_EVENTS
EXPECTED_RULES = _impl.EXPECTED_RULES
DEFAULT_PROPERTIES = _impl.DEFAULT_PROPERTIES
encode_reply = _impl.encode_reply
encode_error = _impl.encode_error
encode_lipc_str_reply = _impl.encode_lipc_str_reply
encode_signal = _impl.encode_signal
MockDbusPowerServer = _impl.MockDbusPowerServer

__all__ = [
    "POWER_INTERFACE",
    "POWER_EVENTS",
    "EXPECTED_RULES",
    "DEFAULT_PROPERTIES",
    "encode_reply",
    "encode_error",
    "encode_lipc_str_reply",
    "encode_signal",
    "MockDbusPowerServer",
]
