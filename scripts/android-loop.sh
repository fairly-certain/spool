#!/usr/bin/env bash
# Fast inner loop: build, install, launch, crash-check, and optionally screenshot spool-android.
# Usage: scripts/android-loop.sh [options]
#   --abi x86_64|arm64-v8a       Target Android ABI (default: x86_64)
#   --profile dev|fast-release|release
#                                Cargo profile (default: fast-release)
#   --serial <adb-serial>        Target ADB device serial
#   --screenshot <path>          Capture a PNG screenshot via adb screencap
#   --bundle-spool-cli <path>    Bundle spool CLI binary into assets/spool-cli/
#   --no-launch                  Install only; skip logcat clear, launch, and crash check
#   --skip-build                 Skip build-android.sh and install existing APK
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ABI="x86_64"
PROFILE="fast-release"
SERIAL=""
SCREENSHOT_PATH=""
BUNDLE_SPOOL_CLI=""
NO_LAUNCH=0
SKIP_BUILD=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --abi)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --abi" >&2
        exit 2
      fi
      shift
      ABI="$1"
      ;;
    --abi=*) ABI="${1#--abi=}" ;;
    --profile)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --profile" >&2
        exit 2
      fi
      shift
      PROFILE="$1"
      ;;
    --profile=*) PROFILE="${1#--profile=}" ;;
    --serial)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --serial" >&2
        exit 2
      fi
      shift
      SERIAL="$1"
      ;;
    --serial=*) SERIAL="${1#--serial=}" ;;
    --screenshot)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --screenshot" >&2
        exit 2
      fi
      shift
      SCREENSHOT_PATH="$1"
      ;;
    --screenshot=*) SCREENSHOT_PATH="${1#--screenshot=}" ;;
    --bundle-spool-cli)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --bundle-spool-cli" >&2
        exit 2
      fi
      shift
      BUNDLE_SPOOL_CLI="$1"
      ;;
    --bundle-spool-cli=*) BUNDLE_SPOOL_CLI="${1#--bundle-spool-cli=}" ;;
    --no-launch) NO_LAUNCH=1 ;;
    --skip-build) SKIP_BUILD=1 ;;
    --help|-h)
      sed -n '2,11p' "$0"
      exit 0
      ;;
    *)
      echo "unknown option: $1" >&2
      exit 2
      ;;
  esac
  shift
done

case "$ABI" in
  x86_64|arm64-v8a) ;;
  *)
    echo "unsupported ABI: $ABI (expected x86_64 or arm64-v8a)" >&2
    exit 2
    ;;
esac

case "$PROFILE" in
  dev|fast-release|release) ;;
  *)
    echo "unsupported profile: $PROFILE (expected dev, fast-release, or release)" >&2
    exit 2
    ;;
esac

if [ -n "$BUNDLE_SPOOL_CLI" ] && [ ! -f "$BUNDLE_SPOOL_CLI" ]; then
  echo "error: --bundle-spool-cli binary not found: $BUNDLE_SPOOL_CLI" >&2
  exit 1
fi

if ! command -v adb >/dev/null 2>&1; then
  echo "error: adb not found on PATH" >&2
  exit 1
fi

now_ms() {
  python3 -c 'import time; print(int(time.monotonic() * 1000))'
}

fmt_ms() {
  local ms="$1"
  awk -v ms="$ms" 'BEGIN { printf "%.2fs (%d ms)", ms / 1000.0, ms }'
}

if [ -n "${CARGO_TARGET_DIR+x}" ] && [ -z "$CARGO_TARGET_DIR" ]; then
  unset CARGO_TARGET_DIR
fi
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
case "$TARGET_DIR" in
  /*) ;;
  *) TARGET_DIR="${PWD%/}/$TARGET_DIR" ;;
esac
APK_PATH="$TARGET_DIR/android/spool-android/$ABI/spool-android-$ABI.apk"

TOTAL_START_MS="$(now_ms)"
BUILD_MS=0
INSTALL_MS=0
LAUNCH_MS=0
SHOT_MS=0

if [ "$SKIP_BUILD" -eq 0 ]; then
  BUILD_ARGS=(--abi "$ABI" --profile "$PROFILE" --output "$APK_PATH")
  if [ -n "$BUNDLE_SPOOL_CLI" ]; then
    BUILD_ARGS+=(--bundle-spool-cli "$BUNDLE_SPOOL_CLI")
  fi
  BUILD_START_MS="$(now_ms)"
  "$ROOT/scripts/build-android.sh" "${BUILD_ARGS[@]}"
  BUILD_END_MS="$(now_ms)"
  BUILD_MS=$((BUILD_END_MS - BUILD_START_MS))
fi

if [ ! -f "$APK_PATH" ]; then
  echo "error: APK not found: $APK_PATH" >&2
  exit 1
fi

ADB_CMD=(adb)
if [ -n "$SERIAL" ]; then
  ADB_CMD+=(-s "$SERIAL")
fi

echo "Installing $APK_PATH..."
INSTALL_START_MS="$(now_ms)"
"${ADB_CMD[@]}" install -r "$APK_PATH"
INSTALL_END_MS="$(now_ms)"
INSTALL_MS=$((INSTALL_END_MS - INSTALL_START_MS))

PKG="dev.fairlycertain.spool"
ACTIVITY="$PKG/.SpoolActivity"

if [ "$NO_LAUNCH" -eq 0 ]; then
  LAUNCH_START_MS="$(now_ms)"
  "${ADB_CMD[@]}" logcat -c
  echo "Launching $ACTIVITY..."
  "${ADB_CMD[@]}" shell am start -n "$ACTIVITY"
  sleep 2

  LOGCAT_TMP="$(mktemp "${TMPDIR:-/tmp}/spool-logcat.XXXXXX")"
  SHOT_TMP=""
  cleanup() {
    rm -f "$LOGCAT_TMP"
    if [ -n "$SHOT_TMP" ]; then
      rm -f "$SHOT_TMP"
    fi
  }
  trap cleanup EXIT

  "${ADB_CMD[@]}" logcat -d > "$LOGCAT_TMP"
  if ! python3 - "$PKG" "$LOGCAT_TMP" <<'PY'; then
import re
import sys

pkg = sys.argv[1]
log_path = sys.argv[2]
with open(log_path, "r", encoding="utf-8", errors="replace") as fh:
    lines = fh.read().splitlines()

pkg_re = re.compile(rf"(?<![A-Za-z0-9._]){re.escape(pkg)}(?![A-Za-z0-9._])")
proc_re = re.compile(r"\bProcess:\s+([A-Za-z0-9._]+)")
native_re = re.compile(r"\b(?:SIGSEGV|SIGABRT)\b")

matches: list[tuple[int, str]] = []
for i, line in enumerate(lines):
    if "FATAL EXCEPTION" in line:
        for j in range(i + 1, min(i + 9, len(lines))):
            m = proc_re.search(lines[j])
            if m:
                if m.group(1) == pkg:
                    matches.append((i, "\n".join(lines[i : min(i + 20, len(lines))])))
                break
    elif native_re.search(line):
        window = lines[max(0, i - 5) : min(len(lines), i + 16)]
        if any(pkg_re.search(w) for w in window):
            matches.append((i, "\n".join(window)))

if matches:
    print(f"error: fatal crash detected for {pkg}:", file=sys.stderr)
    seen: set[int] = set()
    for idx, snippet in matches:
        if idx in seen:
            continue
        seen.add(idx)
        print(snippet, file=sys.stderr)
        print("---", file=sys.stderr)
    sys.exit(1)
PY
    exit 1
  fi
  LAUNCH_END_MS="$(now_ms)"
  LAUNCH_MS=$((LAUNCH_END_MS - LAUNCH_START_MS))
fi

if [ -n "$SCREENSHOT_PATH" ]; then
  SHOT_START_MS="$(now_ms)"
  mkdir -p "$(dirname "$SCREENSHOT_PATH")"
  SHOT_TMP="$(mktemp "$(dirname "$SCREENSHOT_PATH")/.screencap.XXXXXX")"
  if [ "$NO_LAUNCH" -eq 1 ]; then
    cleanup_shot() {
      if [ -n "$SHOT_TMP" ]; then
        rm -f "$SHOT_TMP"
      fi
    }
    trap cleanup_shot EXIT
  fi
  echo "Capturing screenshot to $SCREENSHOT_PATH..."
  "${ADB_CMD[@]}" exec-out screencap -p > "$SHOT_TMP"
  if [ ! -s "$SHOT_TMP" ]; then
    echo "error: screencap produced an empty file" >&2
    exit 1
  fi
  mv -f "$SHOT_TMP" "$SCREENSHOT_PATH"
  SHOT_TMP=""
  SHOT_END_MS="$(now_ms)"
  SHOT_MS=$((SHOT_END_MS - SHOT_START_MS))
fi

TOTAL_END_MS="$(now_ms)"
TOTAL_MS=$((TOTAL_END_MS - TOTAL_START_MS))

echo "Loop timings:"
if [ "$SKIP_BUILD" -eq 0 ]; then
  printf '  %-13s %s\n' "build" "$(fmt_ms "$BUILD_MS")"
else
  printf '  %-13s skipped\n' "build"
fi
printf '  %-13s %s\n' "install" "$(fmt_ms "$INSTALL_MS")"
if [ "$NO_LAUNCH" -eq 0 ]; then
  printf '  %-13s %s\n' "launch+check" "$(fmt_ms "$LAUNCH_MS")"
else
  printf '  %-13s skipped\n' "launch+check"
fi
if [ -n "$SCREENSHOT_PATH" ]; then
  printf '  %-13s %s\n' "screenshot" "$(fmt_ms "$SHOT_MS")"
fi
printf '  %-13s %s\n' "total" "$(fmt_ms "$TOTAL_MS")"
