#!/usr/bin/env bash
# Build, bundle, sign, and install Spool.app and the spool CLI on macOS.
#
# Usage:
#   scripts/install-macos.sh [--profile release|dev] [--dir /Applications] [--open]

set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "install-macos.sh only runs on macOS." >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

PROFILE="${PROFILE:-release}"
INSTALL_DIR="${INSTALL_DIR:-/Applications}"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"
APP_NAME="Spool.app"
BIN_NAME="spool-desktop"
CLI_PKG="spool-cli"
CLI_BIN="spool"
BUNDLE_NAME="Spool"
BUNDLE_ID="dev.fairlycertain.spool"
OPEN_AFTER=0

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
    --open)
      OPEN_AFTER=1
      shift
      ;;
    -h|--help)
      sed -n '2,6p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

case "$PROFILE" in
  release)
    CARGO_PROFILE="release"
    TARGET_SUBDIR="release"
    ;;
  dev|debug)
    CARGO_PROFILE="dev"
    TARGET_SUBDIR="debug"
    ;;
  *)
    echo "Unsupported profile: $PROFILE (use release or dev)" >&2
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

echo "Building $BIN_NAME and $CLI_BIN CLI ($PROFILE, v$VERSION)..."
# Build separately so `spool` CLI does not unify GUI features with `spool-desktop`.
# Cargo looks for its config from the current folder, not from --manifest-path, so pass it.
env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR \
  cargo build --config "$REPO_DIR/.cargo/config.toml" --manifest-path "$REPO_DIR/Cargo.toml" -p "$BIN_NAME" --profile "$CARGO_PROFILE"
env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR \
  cargo build --config "$REPO_DIR/.cargo/config.toml" --manifest-path "$REPO_DIR/Cargo.toml" -p "$CLI_PKG" --profile "$CARGO_PROFILE"

BIN_PATH="$TARGET_DIR/$TARGET_SUBDIR/$BIN_NAME"
CLI_BIN_PATH="$TARGET_DIR/$TARGET_SUBDIR/$CLI_BIN"
if [[ ! -x "$BIN_PATH" ]]; then
  echo "Expected binary at $BIN_PATH" >&2
  exit 1
fi
if [[ ! -x "$CLI_BIN_PATH" ]]; then
  echo "Expected CLI binary at $CLI_BIN_PATH" >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"
DEST_APP="$INSTALL_DIR/$APP_NAME"
STAGE_DIR=""
NEXT_APP=""
BACKUP_APP=""
CLI_TMP=""
cleanup() {
  if [[ -n "$CLI_TMP" ]]; then
    rm -f "$CLI_TMP"
  fi
  if [[ -n "$NEXT_APP" ]]; then
    rm -rf "$NEXT_APP"
  fi
  if [[ -n "$BACKUP_APP" ]]; then
    if [[ -e "$BACKUP_APP" && ! -e "$DEST_APP" ]]; then
      mv "$BACKUP_APP" "$DEST_APP" || true
    fi
    rm -rf "$BACKUP_APP"
  fi
  if [[ -n "$STAGE_DIR" ]]; then
    rm -rf "$STAGE_DIR"
  fi
}
trap cleanup EXIT
STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/spool-install.XXXXXX")"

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
  <string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key>
  <string>26.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
PLIST

echo "Ad-hoc signing $APP_NAME..."
codesign --force --deep --sign - "$STAGED_APP"
codesign --verify --deep --strict "$STAGED_APP"

echo "Installing $APP_NAME to $DEST_APP..."
NEXT_APP="$INSTALL_DIR/.${APP_NAME}.new.$$"
BACKUP_APP="$INSTALL_DIR/.${APP_NAME}.old.$$"
rm -rf "$NEXT_APP" "$BACKUP_APP"
ditto "$STAGED_APP" "$NEXT_APP"

if [[ -e "$DEST_APP" ]]; then
  mv "$DEST_APP" "$BACKUP_APP"
fi
if ! mv "$NEXT_APP" "$DEST_APP"; then
  if [[ -e "$BACKUP_APP" && ! -e "$DEST_APP" ]]; then
    mv "$BACKUP_APP" "$DEST_APP"
  fi
  rm -rf "$NEXT_APP"
  NEXT_APP=""
  echo "Failed to move $DEST_APP into place" >&2
  exit 1
fi
NEXT_APP=""
rm -rf "$BACKUP_APP"
BACKUP_APP=""

CLI_DIR="$HOME/.local/bin"
mkdir -p "$CLI_DIR"
CLI_TMP="$CLI_DIR/.${CLI_BIN}.new.$$"
install -m 755 "$CLI_BIN_PATH" "$CLI_TMP"
mv -f "$CLI_TMP" "$CLI_DIR/$CLI_BIN"
CLI_TMP=""

echo "Installed $DEST_APP and $CLI_DIR/$CLI_BIN ($PROFILE)."

if [[ "$OPEN_AFTER" -eq 1 ]]; then
  echo "Opening $DEST_APP..."
  open -a "$DEST_APP"
fi
