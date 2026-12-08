#!/bin/sh
# Name: BiliComics for Kindle
# Lean POSIX /bin/sh Kindle launcher (BusyBox ash safe).
#
# Hands off immediately to the static native C supervisor launcher
# (`bilicomics-launcher`), which owns ext3 mirroring, KHOT0001 hot-pages
# prefetch, shared D-Bus powerd observation, KIPC v2 SCM_RIGHTS FD passing,
# cover-sleep, and bounded FIFO log rotation. Keeps a minimal POSIX fallback
# via `kindle-launcher-lib.sh`.
set -eu
umask 077

APP_ID="bilicomics"
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
BILICOMICS_HOME="${BILICOMICS_HOME:-$SCRIPT_DIR}"
export BILICOMICS_HOME

APP_DIR="$BILICOMICS_HOME/app"
DATA_DIR="$BILICOMICS_HOME/data"
CACHE_DIR="${BILICOMICS_APP_CACHE_DIR:-/var/local/bilicomics-app-cache}"
NATIVE_BIN="$APP_DIR/bilicomics-launcher"
CACHE_BIN="$CACHE_DIR/bilicomics-launcher"
APP_BIN="$APP_DIR/bilicomics"
LOCK_DIR="${BILICOMICS_LOCK_DIR:-/tmp/bilicomics-shell-launcher.lock}"
LAUNCHER_MODE="${BILICOMICS_LAUNCHER_MODE:-${KINDLE_LAUNCHER_MODE:-auto}}"
USE_EXT3_CACHE="${BILICOMICS_VAR_LOCAL_CACHE:-${KINDLE_USE_EXT3_CACHE:-1}}"
PROFILE_FILE="$DATA_DIR/device-profile"
ALLOWLIST_FILE="$DATA_DIR/device-allowlist"
FIRMWARE_FILE="${BILICOMICS_FIRMWARE_FILE:-/etc/prettyversion.txt}"

LAUNCHER_LIB=''
for _cand in \
    "$BILICOMICS_HOME/sh/kindle-launcher-lib.sh" \
    "$BILICOMICS_HOME/third_party/kindle-dev-kit/sh/kindle-launcher-lib.sh" \
    "$SCRIPT_DIR/../../third_party/kindle-dev-kit/sh/kindle-launcher-lib.sh"
do
    if [ -r "$_cand" ] && [ ! -L "$_cand" ]; then
        LAUNCHER_LIB=$_cand
        break
    fi
done

if [ -z "$LAUNCHER_LIB" ]; then
    printf '%s: missing kindle-launcher-lib.sh\n' "$APP_ID" >&2
    exit 1
fi
# shellcheck source=../../third_party/kindle-dev-kit/sh/kindle-launcher-lib.sh
. "$LAUNCHER_LIB"

# Fast path: exec the static native C supervisor launcher (prefers ext3 cache).
kindle_maybe_exec_native "$LAUNCHER_MODE" "$USE_EXT3_CACHE" "$CACHE_BIN" "$NATIVE_BIN" "$@"

# Minimal shell fallback when BILICOMICS_LAUNCHER_MODE=shell or native launcher absent.
if [ ! -x "$APP_BIN" ] || [ -L "$APP_BIN" ]; then
    printf '%s: application binary missing or symlinked: %s\n' "$APP_ID" "$APP_BIN" >&2
    exit 1
fi

DEVICE_PROFILE="${BILICOMICS_DEVICE_PROFILE:-}"
if [ -z "$DEVICE_PROFILE" ] && kindle_read_bounded_line "$PROFILE_FILE" 32; then
    DEVICE_PROFILE=$KINDLE_LINE
fi
[ -n "$DEVICE_PROFILE" ] || { printf '%s: configure data/device-profile\n' "$APP_ID" >&2; exit 1; }

if [ -r "$ALLOWLIST_FILE" ]; then
    if ! kindle_parse_prettyversion "$FIRMWARE_FILE" || \
       ! kindle_check_allowlist "$DEVICE_PROFILE" "$KINDLE_FIRMWARE" "$ALLOWLIST_FILE"; then
        printf '%s: unsupported device/firmware (%s / %s)\n' \
            "$APP_ID" "$DEVICE_PROFILE" "${KINDLE_FIRMWARE:-unknown}" >&2
        exit 1
    fi
fi

LOCK_OWNER="$$"
if ! kindle_acquire_lock_dir "$LOCK_DIR" "$LOCK_OWNER"; then
    printf '%s: another launcher instance holds %s\n' "$APP_ID" "$LOCK_DIR" >&2
    exit 0
fi

cleanup() {
    kindle_statusbar_restore_owned "${KINDLE_STATUSBAR_OWNED:-0}" || true
    kindle_release_lock_dir "$LOCK_DIR" "$LOCK_OWNER" || true
}
trap cleanup EXIT INT TERM HUP

mkdir -p "$DATA_DIR/logs"
kindle_statusbar_stop_owned || true

APP_RC=0
"$APP_BIN" --kindle --device "$DEVICE_PROFILE" --data-dir "$DATA_DIR" "$@" || APP_RC=$?
exit "$APP_RC"
