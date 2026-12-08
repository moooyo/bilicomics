#!/bin/sh
set -eu

ROOT=${1:?Supply the isolated remote root}
shift
MODE=manifest
CARGO_PROFILE=${KINDLE_CARGO_PROFILE:-release}
while [ $# -gt 0 ]; do
    case "$1" in
        --byte-verified)
            MODE=byte-verified
            shift
            ;;
        --release-fast)
            CARGO_PROFILE=release-fast
            shift
            ;;
        --profile)
            [ $# -ge 2 ] || { printf 'Usage: %s ROOT [--byte-verified] [--release-fast | --profile release|release-fast]\n' "$0" >&2; exit 64; }
            CARGO_PROFILE=$2
            shift 2
            ;;
        *)
            printf 'Usage: %s ROOT [--byte-verified] [--release-fast | --profile release|release-fast]\n' "$0" >&2
            exit 64
            ;;
    esac
done
case "$CARGO_PROFILE" in
    release) ;;
    release-fast)
        if [ "$MODE" = byte-verified ] || [ "${KINDLE_OFFICIAL_BUNDLE:-0}" = "1" ]; then
            printf '%s\n' 'error: --byte-verified / official bundle cannot be built with profile release-fast' >&2
            exit 64
        fi
        ulimit -n 65536 2>/dev/null || true
        printf 'note: building with Cargo profile %s (fast ThinLTO iteration; staging separately without official ZIP packaging)\n' "$CARGO_PROFILE" >&2
        ;;
    *)
        printf 'error: unsupported Cargo profile: %s (expected release or release-fast)\n' "$CARGO_PROFILE" >&2
        exit 64
        ;;
esac
if [ -f /opt/kindle-toolchain/env.sh ]; then . /opt/kindle-toolchain/env.sh; fi
if [ -f /root/.cargo/env ]; then . /root/.cargo/env; fi
# shellcheck source=third_party/kindle-dev-kit/sh/kindle-cross-build-lib.sh
. "$ROOT/app/third_party/kindle-dev-kit/sh/kindle-cross-build-lib.sh"
TARGET="$KINDLE_RUST_TARGET"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
CARGO_BUILD_JOBS=$(kindle_cargo_build_jobs)
export CARGO_BUILD_JOBS
kindle_require_cmd cargo 'Rust Cargo is required'
kindle_require_cmd python3 'Python 3 is required'
ZIG_BIN=$(kindle_find_zig)
cd "$ROOT/app"
VERSION=$(python3 -c 'import pathlib,tomllib; print(tomllib.loads(pathlib.Path("Cargo.toml").read_text())["package"]["version"])')
case "$VERSION" in *[!A-Za-z0-9._-]*|'') printf '%s\n' 'Invalid package version.' >&2; exit 1 ;; esac
if [ "$CARGO_PROFILE" = "release" ]; then
    STAGING="$ROOT/kindle-package"
else
    STAGING="$ROOT/kindle-package-fast"
fi
RELEASE="$CARGO_TARGET_DIR/$TARGET/$CARGO_PROFILE"
ARCHIVE="$ROOT/app/artifacts/verification/bilicomics-kindle-$VERSION-dev.zip"
BYTE_RECEIPT="${ARCHIVE%.zip}.byte-verification.json"
mkdir -p artifacts/verification
if [ "$MODE" = byte-verified ]; then
    # Do not let a previous build's staging or sidecar describe this archive.
    for path in "$ARCHIVE" "${ARCHIVE%.zip}.manifest.json" "$BYTE_RECEIPT"; do
        if [ -e "$path" ] || [ -L "$path" ]; then
            printf 'Package output already exists: %s\n' "$path" >&2
            exit 1
        fi
    done
    mkdir "$STAGING"
fi
EINK_NATIVE="${BILICOMICS_EINK_NATIVE:-0}"
if [ "$EINK_NATIVE" = "1" ]; then
    STAGING="$ROOT/kindle-eink-package"
    {
        CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUSTFLAGS="-C target-feature=+neon" \
            cargo zigbuild --locked --offline --profile "$CARGO_PROFILE" --target "$TARGET" \
            --no-default-features --features eink-native --bin bilicomics-eink
    } > artifacts/verification/kindle-eink-build.log 2>&1 || {
        cat artifacts/verification/kindle-eink-build.log; exit 1;
    }
else
    RODATA_BUCKETS_LD="$ROOT/app/third_party/kindle-dev-kit/linker/kindle-rodata-buckets.ld"
    USE_SYMBOL_ORDERING=0
    if [ "$CARGO_PROFILE" = "release" ] && [ "${BILICOMICS_SYMBOL_ORDERING:-1}" = "1" ]; then
        USE_SYMBOL_ORDERING=1
    fi
    {
        PATH="$(dirname "$ZIG_BIN"):$PATH" \
        KINDLE_WORK_DIR="$ROOT/app" \
        KINDLE_TARGET="$TARGET" \
        KINDLE_APP_FEATURES="kindle" \
        KINDLE_CARGO_PROFILE="$CARGO_PROFILE" \
        CARGO_TARGET_DIR="$CARGO_TARGET_DIR" \
        KINDLE_CARGO_OFFLINE=1 \
        KINDLE_CARGO_EXTRA_ARGS="--bin bilicomics" \
        KINDLE_SYMBOL_ORDERING="$USE_SYMBOL_ORDERING" \
        KINDLE_TRACE_SYMBOLS="$ROOT/app/packaging/kindle/startup-trace-symbols.txt" \
        KINDLE_RODATA_SCRIPT="$RODATA_BUCKETS_LD" \
            sh "$ROOT/app/third_party/kindle-dev-kit/linker/build-ordered.sh" "$ROOT/app" && \
        CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUSTFLAGS="-C target-feature=+neon" \
            cargo zigbuild --locked --offline --profile "$CARGO_PROFILE" --target "$TARGET" \
            --no-default-features --features kindle --bin kindle-launcher-helper
    } > artifacts/verification/kindle-build.log 2>&1 || {
        cat artifacts/verification/kindle-build.log; exit 1;
    }
fi
"$ZIG_BIN" cc -target arm-linux-musleabihf -Os -static -Wall -Wextra -Werror \
    -I third_party/kindle-dev-kit/c/dbus_lipc \
    -I third_party/kindle-dev-kit/c/native_query \
    -I third_party/kindle-dev-kit/c/hot_pages \
    -I third_party/kindle-dev-kit/c/launcher \
    -o "$RELEASE/bilicomics-launcher" \
    packaging/kindle/bilicomics_launcher.c \
    third_party/kindle-dev-kit/c/dbus_lipc/kindle_dbus.c \
    third_party/kindle-dev-kit/c/dbus_lipc/kindle_upstart_dbus.c \
    third_party/kindle-dev-kit/c/dbus_lipc/kindle_power_observer.c \
    third_party/kindle-dev-kit/c/native_query/kindle_evdev_probe.c \
    third_party/kindle-dev-kit/c/native_query/kindle_native_query.c \
    third_party/kindle-dev-kit/c/native_query/kindle_startup_snapshot.c \
    third_party/kindle-dev-kit/c/hot_pages/kindle_hot_pages.c \
    third_party/kindle-dev-kit/c/launcher/kindle_launcher.c \
    third_party/kindle-dev-kit/c/launcher/kindle_ipc_sock.c \
    third_party/kindle-dev-kit/c/launcher/kindle_display_ctl.c \
    third_party/kindle-dev-kit/c/launcher/kindle_cover_sleep.c \
    third_party/kindle-dev-kit/c/launcher/kindle_supervisor.c \
    third_party/kindle-dev-kit/c/launcher/kindle_supervisor_runner.c
if [ "$EINK_NATIVE" = "1" ]; then
    mkdir -p "$STAGING/bilicomics/app" "$STAGING/bilicomics/assets/fonts" "$STAGING/bilicomics/assets/demo/covers" "$STAGING/bilicomics/assets/demo/pages"
    kindle_stage_binary "$RELEASE/bilicomics-eink" "$STAGING/bilicomics/app/bilicomics-eink"
    kindle_stage_binary "$RELEASE/bilicomics-launcher" "$STAGING/bilicomics/app/bilicomics-launcher"
    for font in NotoSansSC-Regular.otf NotoSerifSC-Regular.otf; do
        gzip -dc "assets/fonts/$font.gz" > "$STAGING/bilicomics/assets/fonts/$font"
        chmod 644 "$STAGING/bilicomics/assets/fonts/$font"
    done
    for demo_file in assets/demo/catalog.json assets/demo/manifest.json assets/demo/qr-login.png assets/demo/covers/*.png assets/demo/pages/*.png; do
        install -m 644 "$demo_file" "$STAGING/bilicomics/$demo_file"
    done
    python3 -B third_party/kindle-dev-kit/tools/arm_elf_check.py \
        --require-hard-float --require-static \
        "$STAGING/bilicomics/app/bilicomics-eink" \
        "$STAGING/bilicomics/app/bilicomics-launcher"
    printf '%s\n' "Staged zero-Slint ARMv7 native package: $STAGING"
    exit 0
fi
mkdir -p "$STAGING/bilicomics/app/config" "$STAGING/bilicomics/assets/fonts" "$STAGING/bilicomics/assets/demo/covers" "$STAGING/bilicomics/assets/demo/pages" "$STAGING/documents"
mkdir -p "$STAGING/notices/kindle-dev-kit" "$STAGING/notices/backend" "$STAGING/notices/fonts" "$STAGING/notices/pinyin" "$STAGING/notices/protocol"
mkdir -p "$STAGING/notices/jpeg"
mkdir -p "$STAGING/notices/image-triangle"
mkdir -p "$STAGING/notices/spatial-dither"
mkdir -p "$STAGING/notices/aidoku-startup"
mkdir -p "$STAGING/notices/aidoku-startup-sequence"
mkdir -p "$STAGING/notices/aidoku-native-library-entry"
kindle_stage_binary "$RELEASE/bilicomics" "$STAGING/bilicomics/app/bilicomics"
kindle_stage_binary "$RELEASE/bilicomics-launcher" "$STAGING/bilicomics/app/bilicomics-launcher"
kindle_stage_binary "$RELEASE/kindle-launcher-helper" "$STAGING/bilicomics/app/kindle-launcher-helper"
cp packaging/kindle/launch.sh "$STAGING/bilicomics/launch.sh"
install -m 644 packaging/kindle/bilicomics-library-cover.png "$STAGING/bilicomics/assets/bilicomics-library-cover.png"
for font in NotoSansSC-Regular.otf NotoSansSC-Medium.otf NotoSansSC-Bold.otf NotoSerifSC-Regular.otf NotoSerifSC-Bold.otf; do
    gzip -dc "assets/fonts/$font.gz" > "$STAGING/bilicomics/assets/fonts/$font"
    chmod 644 "$STAGING/bilicomics/assets/fonts/$font"
done
for demo_file in assets/demo/catalog.json assets/demo/manifest.json assets/demo/qr-login.png assets/demo/covers/*.png assets/demo/pages/*.png; do
    install -m 644 "$demo_file" "$STAGING/bilicomics/$demo_file"
done
cp packaging/kindle/document-launcher.sh "$STAGING/documents/bilicomics.sh"
cp packaging/kindle/device-allowlist.example "$STAGING/bilicomics/app/config/device-allowlist.example"
cp packaging/kindle/device-profile.example "$STAGING/bilicomics/app/config/device-profile.example"
cp packaging/kindle/README.md "$STAGING/README.md"
cp THIRD_PARTY_NOTICES.md "$STAGING/THIRD_PARTY_NOTICES.md"
cp Cargo.lock "$STAGING/notices/Cargo.lock"
cp third_party/kindle-dev-kit/LICENSE third_party/kindle-dev-kit/THIRD_PARTY_NOTICES.md "$STAGING/notices/kindle-dev-kit/"
cp third_party/kindle-dev-kit/crates/slint-backend-kindle/LICENSE-MIT \
    third_party/kindle-dev-kit/crates/slint-backend-kindle/LICENSE-APACHE \
    third_party/kindle-dev-kit/crates/slint-backend-kindle/UPSTREAM_REVISION \
    third_party/kindle-dev-kit/crates/slint-backend-kindle/PATCHES.md "$STAGING/notices/backend/"
cp assets/fonts/OFL.txt assets/fonts/NOTICES.txt \
    third_party/kindle-dev-kit/assets/fonts/NotoSansCJK-LICENSE.txt \
    third_party/kindle-dev-kit/assets/fonts/NotoSerifCJK-LICENSE.txt "$STAGING/notices/fonts/"
cp assets/fonts/startup-manifest.json "$STAGING/notices/fonts/startup-manifest.json"
cp third_party/kindle-dev-kit/assets/pinyin/LICENSE-AOSP.txt assets/pinyin/README.md "$STAGING/notices/pinyin/"
cp vendor/bili-protocol/README.md "$STAGING/notices/protocol/README.md"
cp vendor/bili-protocol/wasm3/LICENSE "$STAGING/notices/protocol/wasm3-LICENSE"
cp vendor/bili-protocol/cjson/LICENSE "$STAGING/notices/protocol/cjson-LICENSE"
cp vendor/bili-protocol/legacy_v5/vendor/mbedtls/LICENSE "$STAGING/notices/protocol/mbedtls-LICENSE"
cp third_party/kindle-dev-kit/vendor/zune-jpeg/LICENSE-APACHE third_party/kindle-dev-kit/vendor/zune-jpeg/LICENSE-MIT third_party/kindle-dev-kit/vendor/zune-jpeg/LICENSE-ZLIB \
    third_party/kindle-dev-kit/vendor/zune-jpeg/UPSTREAM.md third_party/kindle-dev-kit/vendor/zune-jpeg/PATCHES.md "$STAGING/notices/jpeg/"
cp third_party/kindle-dev-kit/vendor/zune-jpeg/patches/0001-strict-entropy-completeness.patch "$STAGING/notices/jpeg/"
cp third_party/kindle-dev-kit/vendor/image-triangle-reference-0.25.10/LICENSE-MIT \
    third_party/kindle-dev-kit/vendor/image-triangle-reference-0.25.10/LICENSE-APACHE \
    third_party/kindle-dev-kit/vendor/image-triangle-reference-0.25.10/README.md "$STAGING/notices/image-triangle/"
# Retain original source/license records without staging research images or code.
cp docs/research/aidoku-spatial-dither-20261116/LICENSE.AIDOKU \
    docs/research/aidoku-spatial-dither-20261116/README.md \
    docs/research/aidoku-spatial-dither-20261116/UPSTREAM_FILES.json "$STAGING/notices/spatial-dither/"
cp docs/research/aidoku-startup-20261117/LICENSE.AIDOKU \
    docs/research/aidoku-startup-20261117/README.md \
    docs/research/aidoku-startup-20261117/UPSTREAM_FILES.json "$STAGING/notices/aidoku-startup/"
cp docs/research/aidoku-startup-sequence-20261117/LICENSE.AIDOKU \
    docs/research/aidoku-startup-sequence-20261117/README.md \
    docs/research/aidoku-startup-sequence-20261117/UPSTREAM_FILES.json "$STAGING/notices/aidoku-startup-sequence/"
cp docs/research/aidoku-native-library-entry-20261117/LICENSE.AIDOKU \
    docs/research/aidoku-native-library-entry-20261117/README.md \
    docs/research/aidoku-native-library-entry-20261117/UPSTREAM_FILES.json "$STAGING/notices/aidoku-native-library-entry/"
find "$STAGING" -type f -exec chmod 644 {} +
chmod 755 "$STAGING/bilicomics/app/bilicomics" "$STAGING/bilicomics/app/bilicomics-launcher" "$STAGING/bilicomics/app/kindle-launcher-helper" "$STAGING/bilicomics/launch.sh" \
    "$STAGING/documents/bilicomics.sh"
if [ "$CARGO_PROFILE" != "release" ]; then
    printf '%s\n' "$CARGO_PROFILE" > "$STAGING/.kindle-build-profile"
    printf '%s\n' "Staged ARM fast-iteration tree (non-release, not packaged): $STAGING"
    exit 0
fi
rm -f -- "$STAGING/.kindle-build-profile"
python3 -B third_party/kindle-dev-kit/tools/package_dev_bundle.py --check-staging \
    --staging "$STAGING" \
    --static-arm bilicomics/app/bilicomics \
    --static-arm bilicomics/app/bilicomics-launcher \
    --static-arm bilicomics/app/kindle-launcher-helper
PYTHONDONTWRITEBYTECODE=1 python3 - "$STAGING" "$ARCHIVE" "$MODE" <<'PY'
import json
import pathlib
import sys

sys.path.insert(0, "scripts/verification")
sys.path.insert(0, "third_party/kindle-dev-kit/tools")
from byte_verified_zip import build_deterministic_zip
from verify_package import ALLOWED_FILES, EXECUTABLE_FILES, FIXED_TIMESTAMP

root = pathlib.Path(sys.argv[1])
output = pathlib.Path(sys.argv[2])
write_manifest = sys.argv[3] == "manifest"

for relative in ("bilicomics/launch.sh", "documents/bilicomics.sh"):
    path = root / relative
    data = path.read_bytes().replace(b"\r\n", b"\n")
    if not data.startswith(b"#!/bin/sh\n") or not data.endswith(b"\n") or b"\r" in data or b"\0" in data:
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
if write_manifest:
    import hashlib
    manifest = []
    for relative in members:
        data = (root / relative).read_bytes()
        manifest.append({"path": relative, "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()})
    output.with_suffix(".manifest.json").write_text(
        json.dumps({"development_candidate": True, "device_verified": False, "files": manifest}, indent=2) + "\n"
    )
PY
if [ "$MODE" = byte-verified ]; then
    python3 -B scripts/verification/verify_dev_payload.py --archive "$ARCHIVE" \
        --app-root "$ROOT/app" --staging "$STAGING" --release-dir "$RELEASE" --output "$BYTE_RECEIPT" || {
        rm -f "$ARCHIVE"
        exit 1
    }
fi
