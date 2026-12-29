#!/usr/bin/env bash
# Build, bundle, sign, and install Spool.app and the spool CLI on macOS.
#
# Usage:
#   scripts/install-macos.sh [--profile fast-release|release|dev] [--dir /Applications] [--app-only] [--open]
#
# Re-run at any time to replace /Applications/Spool.app atomically (if Spool is currently
# running, it is quit cleanly before swapping and relaunched afterward).

set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "install-macos.sh only runs on macOS." >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

PROFILE="${PROFILE:-fast-release}"
INSTALL_DIR="${INSTALL_DIR:-/Applications}"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"
APP_NAME="Spool.app"
BIN_NAME="spool-desktop"
CLI_PKG="spool-cli"
CLI_BIN="spool"
BUNDLE_NAME="Spool"
BUNDLE_ID="${BUNDLE_ID:-dev.fairlycertain.spool}"
CODESIGN_IDENTITY="${CODESIGN_IDENTITY:-}"
OPEN_AFTER=0
APP_ONLY=0

detect_codesign_identity() {
  local identities pattern found
  identities="$(security find-identity -v -p codesigning 2>/dev/null || true)"
  for pattern in "Fairly Certain Dev" "Apple Development:" "Developer ID Application:"; do
    found="$(printf '%s\n' "$identities" | sed -n "s/.*\"\\([^\"]*${pattern}[^\"]*\\)\".*/\\1/p" | head -n 1)"
    if [[ -n "$found" ]]; then
      printf '%s\n' "$found"
      return 0
    fi
  done
  printf '%s\n' "-"
}

if [[ -z "$CODESIGN_IDENTITY" ]]; then
  CODESIGN_IDENTITY="$(detect_codesign_identity)"
fi

while [[ $# -gt 0 ]]; do
  case "$1" in
    --profile)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Missing value for --profile" >&2
        exit 2
      fi
      PROFILE="$2"
      shift 2
      ;;
    --dir)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Missing value for --dir" >&2
        exit 2
      fi
      INSTALL_DIR="$2"
      shift 2
      ;;
    --app-only)
      APP_ONLY=1
      shift
      ;;
    --open)
      OPEN_AFTER=1
      shift
      ;;
    -h|--help)
      sed -n '2,8p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

case "$PROFILE" in
  fast-release)
    CARGO_PROFILE="fast-release"
    TARGET_SUBDIR="fast-release"
    ;;
  release)
    CARGO_PROFILE="release"
    TARGET_SUBDIR="release"
    ;;
  dev|debug)
    CARGO_PROFILE="dev"
    TARGET_SUBDIR="debug"
    ;;
  *)
    echo "Unsupported profile: $PROFILE (use fast-release, release, or dev)" >&2
    exit 2
    ;;
esac

VERSION="$(python3 - "$REPO_DIR/Cargo.toml" <<'PY'
import sys
import tomllib
from pathlib import Path

manifest = Path(sys.argv[1])
data = tomllib.loads(manifest.read_text(encoding="utf-8"))
version = data.get("workspace", {}).get("package", {}).get("version")
if not isinstance(version, str) or not version.strip():
    raise SystemExit(f"Missing non-empty [workspace.package].version in {manifest}")
print(version.strip())
PY
)"
if ! [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Cargo.toml version '$VERSION' must be strict MAJOR.MINOR.PATCH for CFBundleShortVersionString." >&2
  exit 1
fi

GIT_SHA="$(git -C "$REPO_DIR" rev-parse --short HEAD 2>/dev/null || echo "dev")"
BUILD_NUMBER="${BUILD_NUMBER:-$(git -C "$REPO_DIR" rev-list --count HEAD 2>/dev/null || echo 1)}"
if ! [[ "$BUILD_NUMBER" =~ ^[0-9]+$ ]] || [[ "$BUILD_NUMBER" -lt 1 ]]; then
  BUILD_NUMBER=1
fi

BUILD_PKGS=(-p "$BIN_NAME")
if [[ "$APP_ONLY" -eq 0 ]]; then
  BUILD_PKGS+=(-p "$CLI_PKG")
  echo "Building $BIN_NAME and $CLI_BIN CLI ($PROFILE, v$VERSION build $BUILD_NUMBER, $GIT_SHA)..."
else
  echo "Building $BIN_NAME ($PROFILE, v$VERSION build $BUILD_NUMBER, $GIT_SHA)..."
fi

# Cargo looks for its config from the current folder, not from --manifest-path, so pass it.
# Keep Ohm active for `dev` installs; strip Ohm env vars for `fast-release` and `release`.
if [[ "$CARGO_PROFILE" == "dev" ]]; then
  cargo build --config "$REPO_DIR/.cargo/config.toml" --manifest-path "$REPO_DIR/Cargo.toml" "${BUILD_PKGS[@]}" --profile "$CARGO_PROFILE"
else
  env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR \
    cargo build --config "$REPO_DIR/.cargo/config.toml" --manifest-path "$REPO_DIR/Cargo.toml" "${BUILD_PKGS[@]}" --profile "$CARGO_PROFILE"
fi

BIN_PATH="$TARGET_DIR/$TARGET_SUBDIR/$BIN_NAME"
CLI_BIN_PATH="$TARGET_DIR/$TARGET_SUBDIR/$CLI_BIN"
if [[ ! -x "$BIN_PATH" ]]; then
  echo "Expected binary at $BIN_PATH" >&2
  exit 1
fi
if [[ "$APP_ONLY" -eq 0 && ! -x "$CLI_BIN_PATH" ]]; then
  echo "Expected CLI binary at $CLI_BIN_PATH" >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"
INSTALL_DIR="$(cd "$INSTALL_DIR" && pwd -P)"
DEST_APP="$INSTALL_DIR/$APP_NAME"
STAGE_DIR=""
CLI_TMP=""
cleanup() {
  if [[ -n "$CLI_TMP" ]]; then
    rm -f "$CLI_TMP"
  fi
  if [[ -n "$STAGE_DIR" ]]; then
    rm -rf "$STAGE_DIR"
  fi
}
trap cleanup EXIT

# Stage inside a hidden temp directory on the same volume so RENAME_SWAP is atomic
# and never exposes sibling `.Spool.app.new` bundles to Spotlight inside /Applications.
STAGE_DIR="$(mktemp -d "${INSTALL_DIR}/.spool-stage.XXXXXX")"
STAGED_APP="$STAGE_DIR/$APP_NAME"
mkdir -p "$STAGED_APP/Contents/MacOS" "$STAGED_APP/Contents/Resources"
install -m 755 "$BIN_PATH" "$STAGED_APP/Contents/MacOS/$BIN_NAME"

HAS_ICON=0
if [[ -f "$REPO_DIR/assets/icons/Spool.icns" ]]; then
  install -m 644 "$REPO_DIR/assets/icons/Spool.icns" "$STAGED_APP/Contents/Resources/Spool.icns"
  HAS_ICON=1
fi

ICON_PLIST_ENTRY=""
if [[ "$HAS_ICON" -eq 1 ]]; then
  ICON_PLIST_ENTRY=$'  <key>CFBundleIconFile</key>\n  <string>'"${BUNDLE_NAME}"$'</string>\n'
fi

cat > "$STAGED_APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>${BUNDLE_NAME}</string>
  <key>CFBundleExecutable</key>
  <string>${BIN_NAME}</string>
${ICON_PLIST_ENTRY}  <key>CFBundleIdentifier</key>
  <string>${BUNDLE_ID}</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>${BUNDLE_NAME}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${BUILD_NUMBER}</string>
  <key>SpoolBuildSHA</key>
  <string>${GIT_SHA}</string>
  <key>LSMinimumSystemVersion</key>
  <string>26.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key>
  <true/>
</dict>
</plist>
PLIST

echo "Signing $APP_NAME ($CODESIGN_IDENTITY)..."
if [[ "$CODESIGN_IDENTITY" == "-" ]]; then
  echo "Warning: ad-hoc signing ('-') does not preserve macOS Full Disk Access across rebuilds; install a local dev cert or Developer ID to keep browser cookie permissions." >&2
  codesign --force --deep --identifier "$BUNDLE_ID" --sign "-" "$STAGED_APP" >/dev/null
else
  codesign --force --deep --options runtime --identifier "$BUNDLE_ID" --sign "$CODESIGN_IDENTITY" "$STAGED_APP" >/dev/null
fi
codesign --verify --deep --strict "$STAGED_APP"
touch "$STAGED_APP"

running_desktop_pids() {
  ps -axo pid=,comm= | BIN="$DEST_APP/Contents/MacOS/$BIN_NAME" awk '
    { pid = $1; sub(/^ *[0-9]+ +/, ""); if ($0 == ENVIRON["BIN"]) print pid }'
}

quit_app() {
  osascript -l JavaScript - "$1" >/dev/null 2>&1 <<'EOF'
ObjC.import("AppKit");
function run([pid]) {
  const app = $.NSRunningApplication.runningApplicationWithProcessIdentifier(Number(pid));
  if (app.isNil() || !app.terminate) throw new Error("failed to terminate");
}
EOF
}

stop_running_desktop() {
  local pids pid deadline
  pids="$(running_desktop_pids)"
  [[ -n "$pids" ]] || return 0
  OPEN_AFTER=1
  for pid in $pids; do
    quit_app "$pid" || kill "$pid" 2>/dev/null || true
  done
  deadline=$((SECONDS + 5))
  while [[ -n "$(running_desktop_pids)" ]]; do
    if ((SECONDS >= deadline)); then
      for pid in $(running_desktop_pids); do
        kill "$pid" 2>/dev/null || true
      done
      sleep 0.2
      break
    fi
    sleep 0.1
  done
}

# Exchanges two directories on the same volume in one atomic syscall (`renamex_np` RENAME_SWAP).
swap_dirs() {
  osascript -l JavaScript - "$1" "$2" >/dev/null <<'EOF'
ObjC.bindFunction("renamex_np", ["int", ["char *", "char *", "unsigned int"]]);
function run([one, other]) {
  if ($.renamex_np(one, other, 2) !== 0) throw new Error("could not swap " + other);
}
EOF
}

stop_running_desktop

echo "Installing $APP_NAME to $DEST_APP..."
if [[ -e "$DEST_APP" ]]; then
  swap_dirs "$STAGED_APP" "$DEST_APP"
else
  mv "$STAGED_APP" "$DEST_APP"
fi
touch "$DEST_APP"

CLI_DIR="$HOME/.local/bin"
if [[ "$APP_ONLY" -eq 0 ]]; then
  mkdir -p "$CLI_DIR"
  CLI_TMP="$CLI_DIR/.${CLI_BIN}.new.$$"
  install -m 755 "$CLI_BIN_PATH" "$CLI_TMP"
  mv -f "$CLI_TMP" "$CLI_DIR/$CLI_BIN"
  CLI_TMP=""
fi

LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
if [[ -x "$LSREGISTER" ]]; then
  "$LSREGISTER" -f "$DEST_APP" >/dev/null 2>&1 || true
fi
if command -v mdimport >/dev/null 2>&1; then
  mdimport "$DEST_APP" >/dev/null 2>&1 || true
fi

if [[ "$APP_ONLY" -eq 0 ]]; then
  INSTALLED_DESC="$DEST_APP and $CLI_DIR/$CLI_BIN"
else
  INSTALLED_DESC="$DEST_APP"
fi

if [[ "$CODESIGN_IDENTITY" == "-" ]]; then
  echo "Installed $INSTALLED_DESC ($PROFILE, v$VERSION build $BUILD_NUMBER, $GIT_SHA, ad-hoc signed)."
else
  echo "Installed $INSTALLED_DESC ($PROFILE, v$VERSION build $BUILD_NUMBER, $GIT_SHA, signed with '$CODESIGN_IDENTITY')."
fi

if [[ "$OPEN_AFTER" -eq 1 ]]; then
  echo "Opening $DEST_APP..."
  open -a "$DEST_APP"
fi
