#!/usr/bin/env bash
# Build and install Spool (`spool-desktop` and `spool` CLI) on Linux.
#
# Usage:
#   scripts/install-linux.sh [--profile fast-release|release|dev] [--app-only]

set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  echo "install-linux.sh only runs on Linux." >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"

PROFILE="${PROFILE:-fast-release}"
APP_ID="dev.fairlycertain.spool"
BIN_NAME="spool-desktop"
CLI_PKG="spool-cli"
CLI_BIN="spool"
APP_ONLY=0
BIN_DIR="${HOME}/.local/bin"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
ICON_SRC="$REPO_DIR/assets/icons/png/icon_256.png"
ICON_DIR="$DATA_HOME/icons/hicolor/256x256/apps"
ICON_DEST="$ICON_DIR/spool.png"
DESKTOP_DIR="$DATA_HOME/applications"
DESKTOP_FILE="$DESKTOP_DIR/${APP_ID}.desktop"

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
    --app-only)
      APP_ONLY=1
      shift
      ;;
    -h|--help)
      sed -n '2,5p' "${BASH_SOURCE[0]}"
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

BUILD_PKGS=(-p "$BIN_NAME")
if [[ "$APP_ONLY" -eq 0 ]]; then
  BUILD_PKGS+=(-p "$CLI_PKG")
  echo "Building $BIN_NAME and $CLI_BIN CLI ($PROFILE, v$VERSION)..."
else
  echo "Building $BIN_NAME ($PROFILE, v$VERSION)..."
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

BIN_TMP=""
CLI_TMP=""
ICON_TMP=""
DESKTOP_TMP=""
cleanup() {
  rm -f ${BIN_TMP:+"$BIN_TMP"} ${CLI_TMP:+"$CLI_TMP"} ${ICON_TMP:+"$ICON_TMP"} ${DESKTOP_TMP:+"$DESKTOP_TMP"}
}
trap cleanup EXIT

mkdir -p "$BIN_DIR"
BIN_TMP="$BIN_DIR/.${BIN_NAME}.new.$$"
install -m 755 "$BIN_PATH" "$BIN_TMP"
mv -f "$BIN_TMP" "$BIN_DIR/$BIN_NAME"
BIN_TMP=""

if [[ "$APP_ONLY" -eq 0 ]]; then
  CLI_TMP="$BIN_DIR/.${CLI_BIN}.new.$$"
  install -m 755 "$CLI_BIN_PATH" "$CLI_TMP"
  mv -f "$CLI_TMP" "$BIN_DIR/$CLI_BIN"
  CLI_TMP=""
fi

if [[ -f "$ICON_SRC" ]]; then
  mkdir -p "$ICON_DIR"
  ICON_TMP="$ICON_DIR/.spool.png.new.$$"
  install -m 644 "$ICON_SRC" "$ICON_TMP"
  mv -f "$ICON_TMP" "$ICON_DEST"
  ICON_TMP=""
fi

mkdir -p "$DESKTOP_DIR"
DESKTOP_TMP="$DESKTOP_DIR/.${APP_ID}.desktop.new.$$"
cat > "$DESKTOP_TMP" <<DESKTOP
[Desktop Entry]
Version=1.0
Type=Application
Name=Spool
Exec="${BIN_DIR}/${BIN_NAME}"
Icon=spool
Terminal=false
Categories=AudioVideo;Network;Utility;
StartupWMClass=spool-desktop
DESKTOP
mv -f "$DESKTOP_TMP" "$DESKTOP_FILE"
DESKTOP_TMP=""

echo "Installed $BIN_DIR/$BIN_NAME, $BIN_DIR/$CLI_BIN (v$VERSION), and $DESKTOP_FILE ($PROFILE)."
