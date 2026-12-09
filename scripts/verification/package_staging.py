#!/usr/bin/env python3
"""Package and optionally byte-verify a staged BiliComics Kindle bundle."""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--staging", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--mode", choices=("manifest", "byte-verified"), default="manifest")
    parser.add_argument("--app-root", type=Path, required=True)
    parser.add_argument("--release-dir", type=Path, required=True)
    args = parser.parse_args()

    app_root = args.app_root.resolve()
    root = args.staging.resolve()
    output = args.output.resolve()

    sys.path.insert(0, str(app_root / "scripts/verification"))
    sys.path.insert(0, str(app_root / "third_party/kindle-dev-kit/tools"))
    from byte_verified_zip import build_deterministic_zip  # type: ignore[import-not-found]
    from verify_package import (  # type: ignore[import-not-found]
        ALLOWED_FILES,
        EXECUTABLE_FILES,
        FIXED_TIMESTAMP,
    )

    for relative in ("bilicomics/launch.sh", "documents/bilicomics.sh"):
        path = root / relative
        data = path.read_bytes().replace(b"\r\n", b"\n")
        if (
            not data.startswith(b"#!/bin/sh\n")
            or not data.endswith(b"\n")
            or b"\r" in data
            or b"\0" in data
        ):
            raise RuntimeError(f"Invalid POSIX shell package input: {relative}")
        path.write_bytes(data)

    members = build_deterministic_zip(
        root,
        output,
        executable_paths=EXECUTABLE_FILES,
        executable_suffixes=(),
        allowed_paths=set(ALLOWED_FILES),
        forbidden_dir_names=(),
        date_time=FIXED_TIMESTAMP,
    )

    if args.mode == "manifest":
        manifest = []
        for relative in members:
            data = (root / relative).read_bytes()
            manifest.append(
                {
                    "path": relative,
                    "bytes": len(data),
                    "sha256": hashlib.sha256(data).hexdigest(),
                }
            )
        output.with_suffix(".manifest.json").write_text(
            json.dumps(
                {"development_candidate": True, "device_verified": False, "files": manifest},
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
    else:
        receipt = output.with_suffix(".byte-verification.json")
        cmd = [
            sys.executable,
            "-B",
            str(app_root / "scripts/verification/verify_dev_payload.py"),
            "--archive",
            str(output),
            "--app-root",
            str(app_root),
            "--staging",
            str(root),
            "--release-dir",
            str(args.release_dir.resolve()),
            "--output",
            str(receipt),
        ]
        proc = subprocess.run(cmd, cwd=app_root)
        if proc.returncode != 0:
            if output.exists():
                output.unlink()
            return proc.returncode
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
