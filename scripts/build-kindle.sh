#!/bin/sh
# Delegates declarative cross-build, launcher compilation, staging, ELF checks,
# and byte-verified packaging to `third_party/kindle-dev-kit/tools/build_app.py`.
set -eu

ROOT=${1:?Supply the isolated remote root}
shift
BYTE_VERIFIED=0
CARGO_PROFILE=${KINDLE_CARGO_PROFILE:-release}
while [ $# -gt 0 ]; do
    case "$1" in
        --byte-verified)
            BYTE_VERIFIED=1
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

if [ -f /opt/kindle-toolchain/env.sh ]; then . /opt/kindle-toolchain/env.sh; fi
if [ -f /root/.cargo/env ]; then . /root/.cargo/env; fi
# shellcheck source=third_party/kindle-dev-kit/sh/kindle-cross-build-lib.sh
. "$ROOT/app/third_party/kindle-dev-kit/sh/kindle-cross-build-lib.sh"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
CARGO_BUILD_JOBS=$(kindle_cargo_build_jobs)
export CARGO_BUILD_JOBS
if [ "$CARGO_PROFILE" = "release" ]; then
    STAGING="$ROOT/kindle-package"
else
    ulimit -n 65536 2>/dev/null || true
    STAGING="$ROOT/kindle-package-fast"
fi

if [ "$BYTE_VERIFIED" = "1" ]; then
    exec python3 -B "$ROOT/app/third_party/kindle-dev-kit/tools/build_app.py" \
        --app-root "$ROOT/app" \
        --kdk-root "$ROOT/app/third_party/kindle-dev-kit" \
        --profile "$CARGO_PROFILE" \
        --staging-dir "$STAGING" \
        --byte-verified
else
    exec python3 -B "$ROOT/app/third_party/kindle-dev-kit/tools/build_app.py" \
        --app-root "$ROOT/app" \
        --kdk-root "$ROOT/app/third_party/kindle-dev-kit" \
        --profile "$CARGO_PROFILE" \
        --staging-dir "$STAGING"
fi
