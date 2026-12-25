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
VERSION="0.1.0"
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

echo "Building $BIN_NAME and $CLI_BIN CLI ($PROFILE)..."
# Build separately so `spool` CLI does not unify GUI features with `spool-desktop`.
# Cargo looks for its config from the current folder, not from --manifest-path, so pass it.
if [[ "$CARGO_PROFILE" == "dev" ]]; then
  cargo build --config "$REPO_DIR/.cargo/config.toml" --manifest-path "$REPO_DIR/Cargo.toml" -p "$BIN_NAME" --profile "$CARGO_PROFILE"
  cargo build --config "$REPO_DIR/.cargo/config.toml" --manifest-path "$REPO_DIR/Cargo.toml" -p "$CLI_PKG" --profile "$CARGO_PROFILE"
else
  env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR \
    cargo build --config "$REPO_DIR/.cargo/config.toml" --manifest-path "$REPO_DIR/Cargo.toml" -p "$BIN_NAME" --profile "$CARGO_PROFILE"
  env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR \
    cargo build --config "$REPO_DIR/.cargo/config.toml" --manifest-path "$REPO_DIR/Cargo.toml" -p "$CLI_PKG" --profile "$CARGO_PROFILE"
fi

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
STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/spool-install.XXXXXX")"
trap 'rm -rf "$STAGE_DIR"' EXIT

STAGED_APP="$STAGE_DIR/$APP_NAME"
mkdir -p "$STAGED_APP/Contents/MacOS" "$STAGED_APP/Contents/Resources"
install -m 755 "$BIN_PATH" "$STAGED_APP/Contents/MacOS/$BIN_NAME"
if [[ -f "$REPO_DIR/assets/icons/Spool.icns" ]]; then
  install -m 644 "$REPO_DIR/assets/icons/Spool.icns" "$STAGED_APP/Contents/Resources/Spool.icns"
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
  <key>CFBundleIconFile</key>
  <string>${BUNDLE_NAME}</string>
  <key>CFBundleIdentifier</key>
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
  <string>14.0</string>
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
  echo "Failed to move $NEXT_APP into $DEST_APP" >&2
  exit 1
fi
rm -rf "$BACKUP_APP"

CLI_DIR="$HOME/.local/bin"
mkdir -p "$CLI_DIR"
install -m 755 "$CLI_BIN_PATH" "$CLI_DIR/.${CLI_BIN}.new.$$"
mv -f "$CLI_DIR/.${CLI_BIN}.new.$$" "$CLI_DIR/$CLI_BIN"

echo "Installed $DEST_APP and $CLI_DIR/$CLI_BIN ($PROFILE)."

if [[ "$OPEN_AFTER" -eq 1 ]]; then
  echo "Opening $DEST_APP..."
  open -a "$DEST_APP"
fi
