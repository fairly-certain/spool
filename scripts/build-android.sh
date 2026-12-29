#!/usr/bin/env bash
# Build and sign the native Android APK for spool-android without Gradle.
# Usage: scripts/build-android.sh [options]
#   --abi x86_64|arm64-v8a       Target Android ABI (default: x86_64)
#   --profile dev|fast-release|release
#                                Cargo profile (default: dev; use fast-release for dev loops)
#   --release                    Alias for --profile release
#   --output <apk-path>          Destination path for the signed APK
#   --bundle-spool-cli <path>    Bundle spool CLI binary into assets/spool-cli/
#   --rune-dir <path>            Path to a fairly-certain/rune checkout
#   --keystore <path>            Signing keystore path (default: cached debug keystore)
#   --keystore-pass <pass>       Keystore password (default: android for debug keystore)
#   --key-alias <alias>          Signing key alias (default: androiddebugkey)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ABI="x86_64"
PROFILE="dev"
TARGET_SUBDIR="debug"
CARGO_PROFILE_ARGS=()
OUTPUT_APK=""
BUNDLE_SPOOL_CLI=""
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
    --profile)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --profile" >&2
        exit 2
      fi
      shift
      PROFILE="$1"
      ;;
    --profile=*) PROFILE="${1#--profile=}" ;;
    --release)
      PROFILE="release"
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
    --bundle-spool-cli)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --bundle-spool-cli" >&2
        exit 2
      fi
      shift
      BUNDLE_SPOOL_CLI="$1"
      ;;
    --bundle-spool-cli=*) BUNDLE_SPOOL_CLI="${1#--bundle-spool-cli=}" ;;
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
      sed -n '2,13p' "$0"
      exit 0
      ;;
    *)
      echo "unknown option: $1" >&2
      exit 2
      ;;
  esac
  shift
done

case "$PROFILE" in
  dev|debug)
    PROFILE="dev"
    TARGET_SUBDIR="debug"
    CARGO_PROFILE_ARGS=()
    ;;
  fast-release)
    TARGET_SUBDIR="fast-release"
    CARGO_PROFILE_ARGS=(--profile fast-release)
    ;;
  release)
    TARGET_SUBDIR="release"
    CARGO_PROFILE_ARGS=(--release)
    ;;
  *)
    echo "unsupported profile: $PROFILE (expected dev, fast-release, or release)" >&2
    exit 2
    ;;
esac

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

if [ -n "$BUNDLE_SPOOL_CLI" ] && [ ! -f "$BUNDLE_SPOOL_CLI" ]; then
  echo "error: --bundle-spool-cli binary not found: $BUNDLE_SPOOL_CLI" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  SHA256_CMD=(sha256sum)
elif command -v shasum >/dev/null 2>&1; then
  SHA256_CMD=(shasum -a 256)
else
  echo "error: neither sha256sum nor shasum found on PATH" >&2
  exit 1
fi

now_ms() {
  python3 -c 'import time; print(int(time.monotonic() * 1000))'
}

fmt_ms() {
  local ms="$1"
  awk -v ms="$ms" 'BEGIN { printf "%.2fs (%d ms)", ms / 1000.0, ms }'
}

sha256_file() {
  "${SHA256_CMD[@]}" "$1" | awk '{print tolower($1)}'
}

sha256_stdin() {
  "${SHA256_CMD[@]}" | awk '{print tolower($1)}'
}

hash_dir_files() {
  local dir="$1"
  local name_pattern="$2"
  local file rel digest
  (
    cd "$dir" || exit 1
    while IFS= read -r file; do
      [ -n "$file" ] || continue
      rel="${file#./}"
      digest="$(sha256_file "$file")"
      printf '%s  %s\n' "$digest" "$rel"
    done < <(find . -type f -name "$name_pattern" ! -path '*/.*' | LC_ALL=C sort)
  ) | sha256_stdin
}

TOTAL_START_MS="$(now_ms)"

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

HOST_OS="$(uname -s)"
case "$HOST_OS" in
  Linux)
    PREBUILT_CANDIDATES=("linux-x86_64")
    SDK_DEFAULTS=("/opt/android-sdk" "$HOME/Android/Sdk")
    ;;
  Darwin)
    PREBUILT_CANDIDATES=("darwin-x86_64" "darwin-aarch64")
    SDK_DEFAULTS=("$HOME/Library/Android/sdk")
    ;;
  *)
    echo "unsupported host OS: $HOST_OS" >&2
    exit 1
    ;;
esac

SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
if [ -z "$SDK" ]; then
  for candidate in "${SDK_DEFAULTS[@]}"; do
    if [ -d "$candidate" ]; then
      SDK="$candidate"
      break
    fi
  done
fi
if [ -z "$SDK" ] || [ ! -d "$SDK" ]; then
  echo "Android SDK not found (set ANDROID_HOME or ANDROID_SDK_ROOT; checked: ${SDK_DEFAULTS[*]})" >&2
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
BUILD_TOOLS_VERSION="$(basename "$BUILD_TOOLS")"
ANDROID_JAR="$PLATFORM_DIR/android.jar"
if [ ! -f "$ANDROID_JAR" ] || [ ! -x "$BUILD_TOOLS/aapt2" ] || [ ! -x "$BUILD_TOOLS/d8" ] || [ ! -x "$BUILD_TOOLS/zipalign" ] || [ ! -x "$BUILD_TOOLS/apksigner" ]; then
  echo "Android SDK platform or build-tools (aapt2, d8, zipalign, apksigner) missing under $SDK" >&2
  exit 1
fi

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

CARGO_START_MS="$(now_ms)"
echo "Building spool-android ($TARGET, $PROFILE)..."
cargo build \
  --manifest-path "$ROOT/Cargo.toml" \
  -p spool-android \
  --lib \
  --target "$TARGET" \
  ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"}
CARGO_END_MS="$(now_ms)"
CARGO_MS=$((CARGO_END_MS - CARGO_START_MS))

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
case "$TARGET_DIR" in
  /*) ;;
  *) TARGET_DIR="${PWD%/}/$TARGET_DIR" ;;
esac
SO_PATH="$TARGET_DIR/$TARGET/$TARGET_SUBDIR/libspool_android.so"
if [ ! -f "$SO_PATH" ]; then
  echo "expected shared library not found: $SO_PATH" >&2
  exit 1
fi

CRATE_DIR="$ROOT/crates/spool-android"
MANIFEST_PATH="$CRATE_DIR/AndroidManifest.xml"
RES_DIR="$CRATE_DIR/res"
APP_KT_DIR="$CRATE_DIR/android/src/main/java"
OUT="$TARGET_DIR/android/spool-android/$ABI"
CACHE_DIR="$OUT/cache"
STAGE_DIR="$OUT/stage"
WORK_TMP=""

cleanup() {
  if [ -n "$WORK_TMP" ] && [ -d "$WORK_TMP" ]; then
    rm -rf "$WORK_TMP"
  fi
}
trap cleanup EXIT

mkdir -p "$CACHE_DIR"
rm -rf "$STAGE_DIR" "$OUT/unaligned.apk" "$OUT/aligned.apk"
mkdir -p "$STAGE_DIR/dex" "$STAGE_DIR/lib/$ABI"
WORK_TMP="$(mktemp -d "$CACHE_DIR/.tmp.XXXXXX")"

ANDROID_JAR_HASH="$(sha256_file "$ANDROID_JAR")"

# Phase: compiled resources (aapt2 compile + link -> cached base APK).
RES_START_MS="$(now_ms)"
RES_CACHE_STATUS="cache miss"
MANIFEST_HASH="$(sha256_file "$MANIFEST_PATH")"
if [ -d "$RES_DIR" ]; then
  RES_FILES_HASH="$(hash_dir_files "$RES_DIR" '*')"
else
  RES_FILES_HASH="no-res"
fi
RES_HASH="$(
  printf 'min_api=%s\nbuild_tools=%s\nandroid_jar=%s\nmanifest=%s\nres=%s\n' \
    "$MIN_API" "$BUILD_TOOLS_VERSION" "$ANDROID_JAR_HASH" "$MANIFEST_HASH" "$RES_FILES_HASH" \
    | sha256_stdin
)"
BASE_APK="$CACHE_DIR/base-$RES_HASH.apk"

if [ -s "$BASE_APK" ]; then
  RES_CACHE_STATUS="cache hit"
  echo "Using cached base APK (${RES_HASH:0:12})."
else
  AAPT2_LINK_ARGS=(
    link
    -I "$ANDROID_JAR"
    --manifest "$MANIFEST_PATH"
  )
  if [ -d "$RES_DIR" ]; then
    echo "Compiling Android resources..."
    mkdir -p "$STAGE_DIR/res-compiled"
    "$BUILD_TOOLS/aapt2" compile --dir "$RES_DIR" -o "$STAGE_DIR/res-compiled/resources.zip"
    AAPT2_LINK_ARGS+=(--auto-add-overlay -R "$STAGE_DIR/res-compiled/resources.zip")
  fi
  AAPT2_LINK_ARGS+=(-o "$WORK_TMP/base.apk")
  echo "Linking Android manifest and resources..."
  "$BUILD_TOOLS/aapt2" "${AAPT2_LINK_ARGS[@]}"
  mv "$WORK_TMP/base.apk" "$BASE_APK"
fi
RES_END_MS="$(now_ms)"
RES_MS=$((RES_END_MS - RES_START_MS))

# Phase: Rune Kotlin + kotlin-stdlib DEX + App Kotlin DEX (cached independently).
KT_START_MS="$(now_ms)"
KT_CACHE_STATUS="cache miss"
RUNE_KT_DIR="$(locate_rune_kotlin_dir)"

KOTLINC_BIN="$(command -v kotlinc || true)"
if [ -z "$KOTLINC_BIN" ] && [ -x "/Applications/Android Studio.app/Contents/plugins/Kotlin/kotlinc/bin/kotlinc" ]; then
  KOTLINC_BIN="/Applications/Android Studio.app/Contents/plugins/Kotlin/kotlinc/bin/kotlinc"
fi
if [ -z "$KOTLINC_BIN" ]; then
  echo "error: kotlinc not found on PATH" >&2
  exit 1
fi
KOTLINC_VERSION="$("$KOTLINC_BIN" -version 2>&1)"
KOTLINC_REAL="$(python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$KOTLINC_BIN")"
KOTLIN_HOME="$(cd "$(dirname "$KOTLINC_REAL")/.." && pwd)"
KOTLIN_STDLIB=""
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
KOTLIN_STDLIB_HASH="$(sha256_file "$KOTLIN_STDLIB")"

RUNE_KT_FILES=()
while IFS= read -r rel_kt; do
  [ -n "$rel_kt" ] || continue
  RUNE_KT_FILES+=("$RUNE_KT_DIR/${rel_kt#./}")
done < <(cd "$RUNE_KT_DIR" && find . -type f -name '*.kt' ! -path './.*' ! -path '*/.*' | LC_ALL=C sort)
if [ "${#RUNE_KT_FILES[@]}" -eq 0 ]; then
  echo "error: no Rune Kotlin sources found in $RUNE_KT_DIR" >&2
  exit 1
fi
RUNE_KT_HASH="$(hash_dir_files "$RUNE_KT_DIR" '*.kt')"
RUNE_HASH="$(
  printf 'min_api=%s\nandroid_jar=%s\nstdlib=%s\nkotlinc=%s\nrune_kt=%s\n' \
    "$MIN_API" "$ANDROID_JAR_HASH" "$KOTLIN_STDLIB_HASH" "$KOTLINC_VERSION" "$RUNE_KT_HASH" \
    | sha256_stdin
)"
RUNE_JAR="$CACHE_DIR/rune-$RUNE_HASH.jar"
RUNE_DEX_ZIP="$CACHE_DIR/rune-dex-$RUNE_HASH.zip"

APP_KT_FILES=()
if [ -d "$APP_KT_DIR" ]; then
  while IFS= read -r rel_kt; do
    [ -n "$rel_kt" ] || continue
    APP_KT_FILES+=("$APP_KT_DIR/${rel_kt#./}")
  done < <(cd "$APP_KT_DIR" && find . -type f -name '*.kt' ! -path './.*' ! -path '*/.*' | LC_ALL=C sort)
  APP_KT_HASH="$(hash_dir_files "$APP_KT_DIR" '*.kt')"
else
  APP_KT_HASH="no-app-kt"
fi
APP_HASH="$(
  printf 'min_api=%s\nandroid_jar=%s\nkotlinc=%s\nrune_hash=%s\napp_kt=%s\n' \
    "$MIN_API" "$ANDROID_JAR_HASH" "$KOTLINC_VERSION" "$RUNE_HASH" "$APP_KT_HASH" \
    | sha256_stdin
)"
APP_DEX_ZIP="$CACHE_DIR/app-dex-$APP_HASH.zip"

MERGED_HASH="$(printf 'rune=%s\napp=%s\n' "$RUNE_HASH" "$APP_HASH" | sha256_stdin)"
MERGED_DEX_ZIP="$CACHE_DIR/merged-dex-$MERGED_HASH.zip"

if [ -s "$MERGED_DEX_ZIP" ]; then
  KT_CACHE_STATUS="cache hit"
  echo "Using cached Kotlin+DEX bundle (${MERGED_HASH:0:12})."
else
  if [ ! -s "$RUNE_JAR" ]; then
    echo "Compiling Rune Kotlin sources (${#RUNE_KT_FILES[@]} files)..."
    "$KOTLINC_BIN" -cp "$ANDROID_JAR" -jvm-target 11 -d "$WORK_TMP/rune.jar" "${RUNE_KT_FILES[@]}"
    mv "$WORK_TMP/rune.jar" "$RUNE_JAR"
  else
    echo "Using cached Rune JAR (${RUNE_HASH:0:12})."
  fi

  if [ ! -s "$RUNE_DEX_ZIP" ]; then
    echo "Dexing Rune + kotlin-stdlib with d8..."
    "$BUILD_TOOLS/d8" --lib "$ANDROID_JAR" --min-api "$MIN_API" --intermediate \
      --output "$WORK_TMP/rune-dex.zip" "$RUNE_JAR" "$KOTLIN_STDLIB"
    mv "$WORK_TMP/rune-dex.zip" "$RUNE_DEX_ZIP"
  else
    echo "Using cached Rune DEX (${RUNE_HASH:0:12})."
  fi

  if [ "${#APP_KT_FILES[@]}" -gt 0 ]; then
    if [ ! -s "$APP_DEX_ZIP" ]; then
      echo "Compiling Spool Kotlin sources (${#APP_KT_FILES[@]} files)..."
      "$KOTLINC_BIN" -cp "$ANDROID_JAR:$RUNE_JAR" -jvm-target 11 -d "$WORK_TMP/app.jar" "${APP_KT_FILES[@]}"
      echo "Dexing Spool classes with d8..."
      "$BUILD_TOOLS/d8" --lib "$ANDROID_JAR" --classpath "$RUNE_JAR" --classpath "$KOTLIN_STDLIB" \
        --min-api "$MIN_API" --intermediate --output "$WORK_TMP/app-dex.zip" "$WORK_TMP/app.jar"
      mv "$WORK_TMP/app-dex.zip" "$APP_DEX_ZIP"
    else
      echo "Using cached Spool DEX (${APP_HASH:0:12})."
    fi
    echo "Merging Rune and Spool DEX with d8..."
    "$BUILD_TOOLS/d8" --lib "$ANDROID_JAR" --min-api "$MIN_API" \
      --output "$WORK_TMP/merged-dex.zip" "$RUNE_DEX_ZIP" "$APP_DEX_ZIP"
  else
    echo "Finalizing Rune DEX with d8..."
    "$BUILD_TOOLS/d8" --lib "$ANDROID_JAR" --min-api "$MIN_API" \
      --output "$WORK_TMP/merged-dex.zip" "$RUNE_DEX_ZIP"
  fi
  mv "$WORK_TMP/merged-dex.zip" "$MERGED_DEX_ZIP"
fi
KT_END_MS="$(now_ms)"
KT_MS=$((KT_END_MS - KT_START_MS))

# Phase: stage fresh APK contents, align, and sign.
PKG_START_MS="$(now_ms)"
echo "Staging and stripping libspool_android.so..."
STAGED_SO="$STAGE_DIR/lib/$ABI/libspool_android.so"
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

unzip -q -j "$MERGED_DEX_ZIP" 'classes*.dex' -d "$STAGE_DIR/dex"
if ! compgen -G "$STAGE_DIR/dex/classes*.dex" >/dev/null; then
  echo "error: no classes*.dex found in $MERGED_DEX_ZIP" >&2
  exit 1
fi

echo "Packaging APK..."
cp "$BASE_APK" "$OUT/unaligned.apk"
(
  cd "$STAGE_DIR/dex" || exit 1
  zip -q "$OUT/unaligned.apk" classes*.dex
)
(
  cd "$STAGE_DIR" || exit 1
  zip -q -0 "$OUT/unaligned.apk" "lib/$ABI/libspool_android.so"
)

if [ -n "$BUNDLE_SPOOL_CLI" ]; then
  echo "Bundling spool CLI into assets/spool-cli/..."
  CLI_SHA256="$(sha256_file "$BUNDLE_SPOOL_CLI")"
  mkdir -p "$STAGE_DIR/assets/spool-cli"
  cp "$BUNDLE_SPOOL_CLI" "$STAGE_DIR/assets/spool-cli/spool"
  printf '%s\n' "$CLI_SHA256" > "$STAGE_DIR/assets/spool-cli/sha256.txt"
  (
    cd "$STAGE_DIR" || exit 1
    zip -q "$OUT/unaligned.apk" assets/spool-cli/spool assets/spool-cli/sha256.txt
  )
fi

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
PKG_END_MS="$(now_ms)"
PKG_MS=$((PKG_END_MS - PKG_START_MS))
TOTAL_MS=$((PKG_END_MS - TOTAL_START_MS))

echo "Timings:"
printf '  %-13s %s\n' "cargo" "$(fmt_ms "$CARGO_MS")"
printf '  %-13s %s [%s]\n' "resources" "$(fmt_ms "$RES_MS")" "$RES_CACHE_STATUS"
printf '  %-13s %s [%s]\n' "kotlin+dex" "$(fmt_ms "$KT_MS")" "$KT_CACHE_STATUS"
printf '  %-13s %s\n' "package+sign" "$(fmt_ms "$PKG_MS")"
printf '  %-13s %s\n' "total" "$(fmt_ms "$TOTAL_MS")"
echo "Built APK: $APK"
