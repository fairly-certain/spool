#!/usr/bin/env bash
# Build and sign the native Android APK for spool-android without Gradle.
# Usage: scripts/build-android.sh [options]
#   --abi x86_64|arm64-v8a       Target Android ABI (default: x86_64)
#   --release                    Build libspool_android.so with Cargo release profile
#   --output <apk-path>          Destination path for the signed APK
#   --rune-dir <path>            Path to a fairly-certain/rune checkout
#   --keystore <path>            Signing keystore path (default: cached debug keystore)
#   --keystore-pass <pass>       Keystore password (default: android for debug keystore)
#   --key-alias <alias>          Signing key alias (default: androiddebugkey)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ABI="x86_64"
PROFILE="debug"
CARGO_PROFILE_ARGS=()
OUTPUT_APK=""
RUNE_DIR_ARG="${RUNE_DIR:-}"
KEYSTORE_ARG=""
KEYSTORE_PASS_ARG=""
KEY_ALIAS_ARG="androiddebugkey"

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
    --release)
      PROFILE="release"
      CARGO_PROFILE_ARGS=(--release)
      ;;
    --output)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --output" >&2
        exit 2
      fi
      shift
      OUTPUT_APK="$1"
      ;;
    --output=*) OUTPUT_APK="${1#--output=}" ;;
    --rune-dir)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --rune-dir" >&2
        exit 2
      fi
      shift
      RUNE_DIR_ARG="$1"
      ;;
    --rune-dir=*) RUNE_DIR_ARG="${1#--rune-dir=}" ;;
    --keystore)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --keystore" >&2
        exit 2
      fi
      shift
      KEYSTORE_ARG="$1"
      ;;
    --keystore=*) KEYSTORE_ARG="${1#--keystore=}" ;;
    --keystore-pass)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --keystore-pass" >&2
        exit 2
      fi
      shift
      KEYSTORE_PASS_ARG="$1"
      ;;
    --keystore-pass=*) KEYSTORE_PASS_ARG="${1#--keystore-pass=}" ;;
    --key-alias)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --key-alias" >&2
        exit 2
      fi
      shift
      KEY_ALIAS_ARG="$1"
      ;;
    --key-alias=*) KEY_ALIAS_ARG="${1#--key-alias=}" ;;
    --help|-h)
      sed -n '2,10p' "$0"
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
  arm64-v8a)
    TARGET="aarch64-linux-android"
    NDK_CLANG_PREFIX="aarch64-linux-android"
    ;;
  x86_64)
    TARGET="x86_64-linux-android"
    NDK_CLANG_PREFIX="x86_64-linux-android"
    ;;
  *)
    echo "unsupported ABI: $ABI (expected x86_64 or arm64-v8a)" >&2
    exit 2
    ;;
esac

locate_rune_kotlin_dir() {
  local sub="crates/rune/android/src/main/java/dev/rune"
  if [ -n "$RUNE_DIR_ARG" ]; then
    if [ -d "$RUNE_DIR_ARG/$sub" ]; then
      printf '%s\n' "$RUNE_DIR_ARG/$sub"
      return 0
    fi
    if [ -d "$RUNE_DIR_ARG/android/src/main/java/dev/rune" ]; then
      printf '%s\n' "$RUNE_DIR_ARG/android/src/main/java/dev/rune"
      return 0
    fi
    echo "Rune Kotlin host sources not found under --rune-dir $RUNE_DIR_ARG" >&2
    return 1
  fi
  local resolved
  resolved="$(
    cargo metadata --manifest-path "$ROOT/Cargo.toml" --format-version 1 \
      | python3 -c '
import json, pathlib, sys
meta = json.load(sys.stdin)
for pkg in meta.get("packages", []):
    if pkg.get("name") == "rune":
        kt = pathlib.Path(pkg["manifest_path"]).parent / "android/src/main/java/dev/rune"
        if kt.is_dir():
            print(kt)
            sys.exit(0)
sys.exit(1)
'
  )" || {
    echo "could not resolve pinned Rune Kotlin host sources from cargo metadata; pass --rune-dir <path>" >&2
    return 1
  }
  printf '%s\n' "$resolved"
}

SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
if [ -z "$SDK" ] || [ ! -d "$SDK" ]; then
  echo "ANDROID_HOME (or ANDROID_SDK_ROOT) is not set" >&2
  exit 1
fi

NDK="${ANDROID_NDK_LATEST_HOME:-${ANDROID_NDK_HOME:-}}"
if [ -z "$NDK" ] && [ -d "$SDK/ndk" ]; then
  NDK="$(find "$SDK/ndk" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | sort -V | tail -n 1)"
fi
if [ -z "$NDK" ] || [ ! -d "$NDK" ]; then
  echo "Android NDK not found (set ANDROID_NDK_LATEST_HOME or ANDROID_NDK_HOME)" >&2
  exit 1
fi

PLATFORM_DIR="$(find "$SDK/platforms" -mindepth 1 -maxdepth 1 -type d -name 'android-*' 2>/dev/null | sort -V | tail -n 1)"
BUILD_TOOLS="$(find "$SDK/build-tools" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | sort -V | tail -n 1)"
ANDROID_JAR="$PLATFORM_DIR/android.jar"
if [ ! -f "$ANDROID_JAR" ] || [ ! -x "$BUILD_TOOLS/aapt2" ] || [ ! -x "$BUILD_TOOLS/d8" ] || [ ! -x "$BUILD_TOOLS/zipalign" ] || [ ! -x "$BUILD_TOOLS/apksigner" ]; then
  echo "Android SDK platform or build-tools (aapt2, d8, zipalign, apksigner) missing under $SDK" >&2
  exit 1
fi

HOST_OS="$(uname -s)"
case "$HOST_OS" in
  Linux) PREBUILT_CANDIDATES=("linux-x86_64") ;;
  Darwin) PREBUILT_CANDIDATES=("darwin-x86_64" "darwin-aarch64") ;;
  *)
    echo "unsupported host OS: $HOST_OS" >&2
    exit 1
    ;;
esac

NDK_BIN=""
for candidate in "${PREBUILT_CANDIDATES[@]}"; do
  if [ -d "$NDK/toolchains/llvm/prebuilt/$candidate/bin" ]; then
    NDK_BIN="$NDK/toolchains/llvm/prebuilt/$candidate/bin"
    break
  fi
done
if [ -z "$NDK_BIN" ]; then
  echo "Android NDK LLVM prebuilt bin directory not found under $NDK/toolchains/llvm/prebuilt" >&2
  exit 1
fi

MIN_API="${MIN_API:-26}"
CC_PATH=""
if [ -x "$NDK_BIN/${NDK_CLANG_PREFIX}${MIN_API}-clang" ]; then
  CC_PATH="$NDK_BIN/${NDK_CLANG_PREFIX}${MIN_API}-clang"
else
  for candidate in "$NDK_BIN/${NDK_CLANG_PREFIX}"*-clang; do
    if [ -x "$candidate" ]; then
      CC_PATH="$candidate"
      break
    fi
  done
fi
AR_PATH="$NDK_BIN/llvm-ar"
if [ -z "$CC_PATH" ] || [ ! -x "$CC_PATH" ]; then
  echo "Android NDK clang not found for $ABI in $NDK_BIN" >&2
  exit 1
fi

TARGET_ENV="${TARGET//-/_}"
TARGET_UPPER="$(printf '%s' "$TARGET_ENV" | tr '[:lower:]' '[:upper:]')"
export "CC_${TARGET_ENV}=$CC_PATH"
export "AR_${TARGET_ENV}=$AR_PATH"
export "CARGO_TARGET_${TARGET_UPPER}_LINKER=$CC_PATH"

if [ -n "${CARGO_TARGET_DIR+x}" ] && [ -z "$CARGO_TARGET_DIR" ]; then
  unset CARGO_TARGET_DIR
fi

echo "Building spool-android ($TARGET, $PROFILE)..."
cargo build \
  --manifest-path "$ROOT/Cargo.toml" \
  -p spool-android \
  --lib \
  --target "$TARGET" \
  ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"}

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
case "$TARGET_DIR" in
  /*) ;;
  *) TARGET_DIR="${PWD%/}/$TARGET_DIR" ;;
esac
SO_PATH="$TARGET_DIR/$TARGET/$PROFILE/libspool_android.so"
if [ ! -f "$SO_PATH" ]; then
  echo "expected shared library not found: $SO_PATH" >&2
  exit 1
fi

RUNE_KT_DIR="$(locate_rune_kotlin_dir)"

CRATE_DIR="$ROOT/crates/spool-android"
MANIFEST_PATH="$CRATE_DIR/AndroidManifest.xml"
RES_DIR="$CRATE_DIR/res"
OUT="$TARGET_DIR/android/spool-android/$ABI"
rm -rf "$OUT"
mkdir -p "$OUT/res-compiled" "$OUT/dex" "$OUT/apk/lib/$ABI"

AAPT2_LINK_ARGS=(
  link
  -I "$ANDROID_JAR"
  --manifest "$MANIFEST_PATH"
)
if [ -d "$RES_DIR" ]; then
  echo "Compiling Android resources..."
  "$BUILD_TOOLS/aapt2" compile --dir "$RES_DIR" -o "$OUT/res-compiled/resources.zip"
  AAPT2_LINK_ARGS+=(--auto-add-overlay -R "$OUT/res-compiled/resources.zip")
fi
AAPT2_LINK_ARGS+=(-o "$OUT/unaligned.apk")

echo "Linking Android manifest and resources..."
"$BUILD_TOOLS/aapt2" "${AAPT2_LINK_ARGS[@]}"

KT_SOURCES=("$RUNE_KT_DIR"/*.kt)
APP_KT_DIR="$CRATE_DIR/android/src/main/java"
if [ -d "$APP_KT_DIR" ]; then
  while IFS= read -r kt_file; do
    KT_SOURCES+=("$kt_file")
  done < <(find "$APP_KT_DIR" -type f -name '*.kt' ! -name '.*' | sort)
fi

echo "Compiling Rune and Spool Kotlin sources (${#KT_SOURCES[@]} files)..."
kotlinc -cp "$ANDROID_JAR" -jvm-target 11 -d "$OUT/classes.jar" "${KT_SOURCES[@]}"

KOTLIN_STDLIB=""
KOTLINC_BIN="$(command -v kotlinc)"
KOTLINC_REAL="$(python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$KOTLINC_BIN")"
KOTLIN_HOME="$(cd "$(dirname "$KOTLINC_REAL")/.." && pwd)"
for candidate in \
  "$KOTLIN_HOME/lib/kotlin-stdlib.jar" \
  "$KOTLIN_HOME/libexec/lib/kotlin-stdlib.jar" \
  "/usr/share/kotlin/lib/kotlin-stdlib.jar"; do
  if [ -f "$candidate" ]; then
    KOTLIN_STDLIB="$candidate"
    break
  fi
done
if [ -z "$KOTLIN_STDLIB" ]; then
  echo "error: kotlin-stdlib.jar not found next to $KOTLINC_REAL" >&2
  exit 1
fi

D8_INPUTS=("$OUT/classes.jar" "$KOTLIN_STDLIB")

echo "Dexing bytecode with d8..."
"$BUILD_TOOLS/d8" --lib "$ANDROID_JAR" --min-api "$MIN_API" --output "$OUT/dex" "${D8_INPUTS[@]}"

echo "Staging and stripping libspool_android.so..."
STAGED_SO="$OUT/apk/lib/$ABI/libspool_android.so"
LLVM_STRIP="$NDK_BIN/llvm-strip"
if [ -x "$LLVM_STRIP" ]; then
  if ! "$LLVM_STRIP" --strip-debug -o "$STAGED_SO" "$SO_PATH"; then
    rm -f "$STAGED_SO"
    echo "warning: llvm-strip --strip-debug failed; packaging unstripped $SO_PATH" >&2
    cp "$SO_PATH" "$STAGED_SO"
  fi
else
  echo "warning: llvm-strip not found in $NDK_BIN; packaging unstripped $SO_PATH" >&2
  cp "$SO_PATH" "$STAGED_SO"
fi

echo "Packaging APK..."
cp "$OUT"/dex/classes*.dex "$OUT/apk/"
(
  cd "$OUT/apk"
  zip -q "$OUT/unaligned.apk" classes*.dex
  zip -q -0 "$OUT/unaligned.apk" "lib/$ABI/libspool_android.so"
)

ZIPALIGN_HELP="$("$BUILD_TOOLS/zipalign" 2>&1 || true)"
if ! printf '%s\n' "$ZIPALIGN_HELP" | grep -Eq '(^|[[:space:]])-P([[:space:]]|<)'; then
  echo "error: $BUILD_TOOLS/zipalign does not support -P 16; install Build-Tools 35.0.0+" >&2
  exit 1
fi

"$BUILD_TOOLS/zipalign" -f -P 16 4 "$OUT/unaligned.apk" "$OUT/aligned.apk"
"$BUILD_TOOLS/zipalign" -c -P 16 4 "$OUT/aligned.apk"

if [ -n "$KEYSTORE_ARG" ]; then
  KEYSTORE="$KEYSTORE_ARG"
  KEYSTORE_PASS="${KEYSTORE_PASS_ARG:-android}"
  if [ ! -f "$KEYSTORE" ]; then
    echo "error: keystore not found: $KEYSTORE" >&2
    exit 1
  fi
else
  KEYSTORE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/spool-android"
  mkdir -p "$KEYSTORE_DIR"
  KEYSTORE="$KEYSTORE_DIR/debug.keystore"
  KEYSTORE_PASS="android"
  if [ ! -f "$KEYSTORE" ]; then
    keytool -genkeypair -noprompt \
      -keystore "$KEYSTORE" \
      -storepass "$KEYSTORE_PASS" \
      -keypass "$KEYSTORE_PASS" \
      -alias "$KEY_ALIAS_ARG" \
      -keyalg RSA \
      -keysize 2048 \
      -validity 10000 \
      -dname "CN=Spool Debug,O=Fairly Certain,C=IE" >/dev/null 2>&1
  fi
fi

APK="${OUTPUT_APK:-$OUT/spool-android-$ABI.apk}"
mkdir -p "$(dirname "$APK")"
"$BUILD_TOOLS/apksigner" sign \
  --ks "$KEYSTORE" \
  --ks-key-alias "$KEY_ALIAS_ARG" \
  --ks-pass "pass:$KEYSTORE_PASS" \
  --key-pass "pass:$KEYSTORE_PASS" \
  --out "$APK" \
  "$OUT/aligned.apk"
"$BUILD_TOOLS/zipalign" -c -P 16 4 "$APK"

echo "Built APK: $APK"
