#!/usr/bin/env bash
# Build (and optionally install + launch) the Taildrop Android APK without Gradle.
# Usage: scripts/build-android.sh [options]
#   --release                  Build the native library with Cargo's release profile (default)
#   --debug                    Build the native library with Cargo's debug profile
#   --abi arm64-v8a|x86_64     Target Android ABI (default: arm64-v8a)
#   --version-name <semver>    Override android:versionName in the packaged APK
#   --version-code <int>       Override android:versionCode in the packaged APK
#   --install                  Install the APK with adb and launch TaildropActivity
#   -h, --help                 Show this help
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE="release"
CARGO_PROFILE_ARGS=(--release)
ABI="arm64-v8a"
VERSION_NAME="${TAILDROP_VERSION_NAME:-}"
VERSION_CODE="${TAILDROP_VERSION_CODE:-}"
INSTALL=0
PKG="taildrop-app"
LIB_STEM="taildrop_app"
APP_ID="dev.hvnxdr.taildrop"
ACTIVITY=".TaildropActivity"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --release)
      PROFILE="release"
      CARGO_PROFILE_ARGS=(--release)
      ;;
    --debug)
      PROFILE="debug"
      CARGO_PROFILE_ARGS=()
      ;;
    --abi)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --abi" >&2
        exit 2
      fi
      shift
      ABI="$1"
      ;;
    --abi=*) ABI="${1#--abi=}" ;;
    --version-name)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --version-name" >&2
        exit 2
      fi
      shift
      VERSION_NAME="$1"
      ;;
    --version-name=*) VERSION_NAME="${1#--version-name=}" ;;
    --version-code)
      if [ "$#" -lt 2 ]; then
        echo "missing value for --version-code" >&2
        exit 2
      fi
      shift
      VERSION_CODE="$1"
      ;;
    --version-code=*) VERSION_CODE="${1#--version-code=}" ;;
    --install) INSTALL=1 ;;
    -h|--help)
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
    echo "unsupported ABI: $ABI (expected arm64-v8a or x86_64)" >&2
    exit 2
    ;;
esac

SRC_MANIFEST="$ROOT/android/AndroidManifest.xml"
if [ ! -f "$SRC_MANIFEST" ]; then
  echo "AndroidManifest.xml not found: $SRC_MANIFEST" >&2
  exit 1
fi

# Resolve Java: keep an existing JAVA_HOME, otherwise use mise's Temurin 17.
if [ -z "${JAVA_HOME:-}" ] || [ ! -x "$JAVA_HOME/bin/java" ]; then
  JAVA_HOME=""
  if command -v mise >/dev/null 2>&1; then
    MISE_JAVA="$(mise where java@temurin-17 2>/dev/null || true)"
    if [ -n "$MISE_JAVA" ] && [ -x "$MISE_JAVA/bin/java" ]; then
      JAVA_HOME="$MISE_JAVA"
    fi
  fi
fi
if [ -z "${JAVA_HOME:-}" ] || [ ! -x "$JAVA_HOME/bin/java" ]; then
  echo "Java not found (set JAVA_HOME or install java@temurin-17 with mise)" >&2
  exit 1
fi
export JAVA_HOME
export PATH="$JAVA_HOME/bin:$PATH"

# Resolve kotlinc: prefer a working one on PATH, otherwise use mise's Kotlin install.
KOTLINC_BIN=""
PATH_KOTLINC="$(command -v kotlinc 2>/dev/null || true)"
if [ -n "$PATH_KOTLINC" ] && [ -x "$PATH_KOTLINC" ] && "$PATH_KOTLINC" -version >/dev/null 2>&1; then
  KOTLINC_BIN="$PATH_KOTLINC"
fi
if [ -z "$KOTLINC_BIN" ] && command -v mise >/dev/null 2>&1; then
  MISE_KOTLIN="$(mise where kotlin 2>/dev/null || true)"
  if [ -n "$MISE_KOTLIN" ]; then
    for candidate in "$MISE_KOTLIN/bin/kotlinc" "$MISE_KOTLIN/kotlinc/bin/kotlinc"; do
      if [ -x "$candidate" ] && "$candidate" -version >/dev/null 2>&1; then
        KOTLINC_BIN="$candidate"
        break
      fi
    done
  fi
fi
if [ -z "$KOTLINC_BIN" ]; then
  echo "kotlinc not found (put it on PATH or install kotlin with mise)" >&2
  exit 1
fi

KOTLINC_REAL="$(readlink -f "$KOTLINC_BIN" 2>/dev/null || true)"
if [ -z "$KOTLINC_REAL" ]; then
  KOTLINC_REAL="$KOTLINC_BIN"
fi
KOTLIN_HOME_DIR="$(cd "$(dirname "$KOTLINC_REAL")/.." && pwd)"
KOTLIN_STDLIB=""
if [ -f "$KOTLIN_HOME_DIR/lib/kotlin-stdlib.jar" ]; then
  KOTLIN_STDLIB="$KOTLIN_HOME_DIR/lib/kotlin-stdlib.jar"
elif [ -f "$KOTLIN_HOME_DIR/libexec/lib/kotlin-stdlib.jar" ]; then
  KOTLIN_STDLIB="$KOTLIN_HOME_DIR/libexec/lib/kotlin-stdlib.jar"
fi
if [ -z "$KOTLIN_STDLIB" ] && command -v mise >/dev/null 2>&1; then
  MISE_KOTLIN="$(mise where kotlin 2>/dev/null || true)"
  if [ -n "$MISE_KOTLIN" ]; then
    for base in "$MISE_KOTLIN" "$MISE_KOTLIN/kotlinc"; do
      if [ -f "$base/lib/kotlin-stdlib.jar" ]; then
        KOTLIN_STDLIB="$base/lib/kotlin-stdlib.jar"
        break
      elif [ -f "$base/libexec/lib/kotlin-stdlib.jar" ]; then
        KOTLIN_STDLIB="$base/libexec/lib/kotlin-stdlib.jar"
        break
      fi
    done
  fi
fi
if [ -z "$KOTLIN_STDLIB" ]; then
  echo "Kotlin stdlib (kotlin-stdlib.jar) not found for $KOTLINC_BIN" >&2
  exit 1
fi

# Resolve the Android SDK, NDK, platform jar, and build-tools.
SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
if [ -z "$SDK" ] || [ ! -d "$SDK" ]; then
  SDK="$HOME/Android/Sdk"
fi
if [ ! -d "$SDK" ]; then
  echo "Android SDK not found (set ANDROID_HOME or install the SDK at $HOME/Android/Sdk)" >&2
  exit 1
fi
export ANDROID_HOME="$SDK"
export ANDROID_SDK_ROOT="$SDK"

NDK="${ANDROID_NDK_LATEST_HOME:-${ANDROID_NDK_HOME:-}}"
if [ -z "$NDK" ] || [ ! -d "$NDK" ]; then
  NDK=""
  if [ -d "$SDK/ndk" ]; then
    NDK="$(ls -1d "$SDK"/ndk/* 2>/dev/null | sort -V | tail -n 1 || true)"
  fi
fi
if [ -z "$NDK" ] || [ ! -d "$NDK" ]; then
  echo "Android NDK not found (set ANDROID_NDK_LATEST_HOME/ANDROID_NDK_HOME or install one under $SDK/ndk)" >&2
  exit 1
fi
export ANDROID_NDK_HOME="$NDK"

PLATFORM_DIR="$(ls -1d "$SDK"/platforms/android-* 2>/dev/null | sort -V | tail -n 1 || true)"
BUILD_TOOLS="$(ls -1d "$SDK"/build-tools/* 2>/dev/null | sort -V | tail -n 1 || true)"
ANDROID_JAR=""
if [ -n "$PLATFORM_DIR" ]; then
  ANDROID_JAR="$PLATFORM_DIR/android.jar"
fi
if [ -z "$BUILD_TOOLS" ] || [ ! -f "$ANDROID_JAR" ] || [ ! -x "$BUILD_TOOLS/aapt2" ] || [ ! -x "$BUILD_TOOLS/d8" ] || [ ! -x "$BUILD_TOOLS/zipalign" ] || [ ! -x "$BUILD_TOOLS/apksigner" ]; then
  echo "Android SDK platform or build-tools (aapt2, d8, zipalign, apksigner) missing under $SDK" >&2
  exit 1
fi

HOST_OS="$(uname -s)"
case "$HOST_OS" in
  Linux) PREBUILT_CANDIDATES=("linux-x86_64") ;;
  Darwin) PREBUILT_CANDIDATES=("darwin-x86_64" "darwin-aarch64") ;;
  *) echo "unsupported host OS for scripts/build-android.sh: $HOST_OS" >&2; exit 1 ;;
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

MIN_API=26
CC_PATH=""
if [ -x "$NDK_BIN/${NDK_CLANG_PREFIX}${MIN_API}-clang" ]; then
  CC_PATH="$NDK_BIN/${NDK_CLANG_PREFIX}${MIN_API}-clang"
else
  BEST_ABOVE_API=""
  BEST_ABOVE_PATH=""
  BEST_BELOW_API=""
  BEST_BELOW_PATH=""
  for candidate in "$NDK_BIN/${NDK_CLANG_PREFIX}"*-clang; do
    [ -x "$candidate" ] || continue
    base="$(basename "$candidate")"
    api="${base#"$NDK_CLANG_PREFIX"}"
    api="${api%-clang}"
    case "$api" in
      ''|*[!0-9]*) continue ;;
    esac
    if [ "$api" -gt "$MIN_API" ]; then
      if [ -z "$BEST_ABOVE_API" ] || [ "$api" -lt "$BEST_ABOVE_API" ]; then
        BEST_ABOVE_API="$api"
        BEST_ABOVE_PATH="$candidate"
      fi
    elif [ "$api" -lt "$MIN_API" ]; then
      if [ -z "$BEST_BELOW_API" ] || [ "$api" -gt "$BEST_BELOW_API" ]; then
        BEST_BELOW_API="$api"
        BEST_BELOW_PATH="$candidate"
      fi
    fi
  done
  if [ -n "$BEST_BELOW_PATH" ]; then
    CC_PATH="$BEST_BELOW_PATH"
  elif [ -n "$BEST_ABOVE_PATH" ]; then
    CC_PATH="$BEST_ABOVE_PATH"
  fi
fi
AR_PATH="$NDK_BIN/llvm-ar"
LLVM_STRIP="$NDK_BIN/llvm-strip"
if [ -z "$CC_PATH" ] || [ ! -x "$CC_PATH" ]; then
  echo "Android NDK clang not found for $ABI (${NDK_CLANG_PREFIX}*-clang) in $NDK_BIN" >&2
  exit 1
fi
if [ ! -x "$AR_PATH" ] || [ ! -x "$LLVM_STRIP" ]; then
  echo "Android NDK llvm-ar or llvm-strip not found in $NDK_BIN" >&2
  exit 1
fi

# Resolve Rune's Kotlin host sources: env override, cargo metadata, then cargo's git checkouts.
if [ -z "${RUNE_ANDROID_KT_DIR:-}" ] || [ ! -d "$RUNE_ANDROID_KT_DIR" ]; then
  RUNE_ANDROID_KT_DIR=""
  CARGO_METADATA="$(cargo metadata --format-version 1 --manifest-path "$ROOT/Cargo.toml" 2>/dev/null || true)"
  if [ -n "$CARGO_METADATA" ]; then
    RUNE_MANIFEST_PATH="$(
      printf '%s' "$CARGO_METADATA" | python3 -c '
import json
import sys

try:
    data = json.load(sys.stdin)
except Exception:
    raise SystemExit(0)
for pkg in data.get("packages", []):
    if pkg.get("name") == "rune":
        print(pkg.get("manifest_path", ""))
        break
' 2>/dev/null || true
    )"
    if [ -n "$RUNE_MANIFEST_PATH" ]; then
      candidate="$(dirname "$RUNE_MANIFEST_PATH")/android/src/main/java/dev/rune"
      if [ -d "$candidate" ]; then
        RUNE_ANDROID_KT_DIR="$candidate"
      fi
    fi
  fi
  if [ -z "$RUNE_ANDROID_KT_DIR" ]; then
    for candidate in "$HOME"/.cargo/git/checkouts/rune-*/*/crates/rune/android/src/main/java/dev/rune; do
      [ -d "$candidate" ] || continue
      if [ -z "$RUNE_ANDROID_KT_DIR" ] || [ "$candidate" -nt "$RUNE_ANDROID_KT_DIR" ]; then
        RUNE_ANDROID_KT_DIR="$candidate"
      fi
    done
  fi
fi
if [ -z "${RUNE_ANDROID_KT_DIR:-}" ] || [ ! -d "$RUNE_ANDROID_KT_DIR" ]; then
  echo "Rune Android Kotlin sources not found (set RUNE_ANDROID_KT_DIR)" >&2
  exit 1
fi

TARGET_ENV="${TARGET//-/_}"
TARGET_UPPER="$(printf '%s' "$TARGET_ENV" | tr '[:lower:]' '[:upper:]')"
export "CC_${TARGET_ENV}=$CC_PATH"
export "AR_${TARGET_ENV}=$AR_PATH"
export "CARGO_TARGET_${TARGET_UPPER}_LINKER=$CC_PATH"

echo "Building $PKG ($TARGET, $PROFILE)..."
cargo build --manifest-path "$ROOT/Cargo.toml" --target "$TARGET" -p "$PKG" --lib ${CARGO_PROFILE_ARGS[@]+"${CARGO_PROFILE_ARGS[@]}"}

SO_PATH="$ROOT/target/$TARGET/$PROFILE/lib${LIB_STEM}.so"
if [ ! -f "$SO_PATH" ]; then
  echo "expected shared library not found: $SO_PATH" >&2
  exit 1
fi

ANDROID_OUT="$ROOT/target/android"
OUT="$ANDROID_OUT/$ABI"
rm -rf "$OUT"
mkdir -p "$OUT/classes" "$OUT/dex" "$OUT/apk/lib/$ABI" "$ANDROID_OUT"

echo "Compiling Android resources and linking manifest..."
"$BUILD_TOOLS/aapt2" compile --dir "$ROOT/android/res" -o "$OUT/res.zip"
AAPT_VERSION_ARGS=()
if [ -n "$VERSION_NAME" ] || [ -n "$VERSION_CODE" ]; then
  AAPT_VERSION_ARGS+=(--replace-version)
  if [ -n "$VERSION_NAME" ]; then
    AAPT_VERSION_ARGS+=(--version-name "$VERSION_NAME")
  fi
  if [ -n "$VERSION_CODE" ]; then
    AAPT_VERSION_ARGS+=(--version-code "$VERSION_CODE")
  fi
fi
"$BUILD_TOOLS/aapt2" link -I "$ANDROID_JAR" --manifest "$SRC_MANIFEST" \
  ${AAPT_VERSION_ARGS[@]+"${AAPT_VERSION_ARGS[@]}"} \
  --java "$OUT/gen" \
  -o "$OUT/unaligned.apk" "$OUT/res.zip"
"$JAVA_HOME/bin/javac" --release 11 -d "$OUT/classes" "$OUT/gen/dev/hvnxdr/taildrop/R.java"
"$JAVA_HOME/bin/jar" cf "$OUT/r-classes.jar" -C "$OUT/classes" .

echo "Compiling Kotlin host (dev.rune + dev.hvnxdr.taildrop)..."
shopt -s nullglob
RUNE_KOTLIN_SOURCES=("$RUNE_ANDROID_KT_DIR"/*.kt)
HOST_KOTLIN_SOURCES=("$ROOT"/android/src/main/java/dev/hvnxdr/taildrop/*.kt)
shopt -u nullglob
if [ "${#RUNE_KOTLIN_SOURCES[@]}" -eq 0 ] || [ "${#HOST_KOTLIN_SOURCES[@]}" -eq 0 ]; then
  echo "Kotlin sources not found (rune: $RUNE_ANDROID_KT_DIR, host: $ROOT/android/src/main/java/dev/hvnxdr/taildrop)" >&2
  exit 1
fi
"$KOTLINC_BIN" -cp "$ANDROID_JAR:$OUT/r-classes.jar" -jvm-target 11 -d "$OUT/classes.jar" \
  "${RUNE_KOTLIN_SOURCES[@]}" "${HOST_KOTLIN_SOURCES[@]}"

D8_INPUTS=("$OUT/classes.jar" "$OUT/r-classes.jar")
if [ -n "$KOTLIN_STDLIB" ]; then
  D8_INPUTS+=("$KOTLIN_STDLIB")
fi

echo "Dexing with d8..."
"$BUILD_TOOLS/d8" --lib "$ANDROID_JAR" --min-api 26 --output "$OUT/dex" "${D8_INPUTS[@]}"

echo "Packaging APK..."
cp "$OUT"/dex/classes*.dex "$OUT/apk/"
STAGED_SO="$OUT/apk/lib/$ABI/lib${LIB_STEM}.so"
"$LLVM_STRIP" --strip-debug -o "$STAGED_SO" "$SO_PATH"
if [ ! -f "$STAGED_SO" ]; then
  echo "failed to strip $SO_PATH into $STAGED_SO" >&2
  exit 1
fi
(
  cd "$OUT/apk"
  zip -q "$OUT/unaligned.apk" classes*.dex
  zip -q -0 "$OUT/unaligned.apk" "lib/$ABI/lib${LIB_STEM}.so"
)

ZIPALIGN_HELP="$("$BUILD_TOOLS/zipalign" 2>&1 || true)"
if ! printf '%s\n' "$ZIPALIGN_HELP" | grep -Eq '(^|[[:space:]])-P([[:space:]]|<)'; then
  echo "error: $BUILD_TOOLS/zipalign does not support -P 16 (16 KiB native library page alignment); install Android SDK Build-Tools 35.0.0 or newer" >&2
  exit 1
fi

"$BUILD_TOOLS/zipalign" -f -P 16 4 "$OUT/unaligned.apk" "$OUT/aligned.apk"

DEFAULT_PERSISTENT_KEYSTORE="${XDG_CONFIG_HOME:-$HOME/.config}/taildrop/android.keystore"
LEGACY_KEYSTORE="$ANDROID_OUT/debug.keystore"
KEYSTORE="${TAILDROP_KEYSTORE_PATH:-$DEFAULT_PERSISTENT_KEYSTORE}"
KEYSTORE_PASS="${TAILDROP_KEYSTORE_PASS:-android}"
KEY_ALIAS="${TAILDROP_KEY_ALIAS:-androiddebugkey}"
KEY_PASS="${TAILDROP_KEY_PASS:-$KEYSTORE_PASS}"

if [ -z "${TAILDROP_KEYSTORE_PATH:-}" ] && [ ! -f "$KEYSTORE" ] && [ -f "$LEGACY_KEYSTORE" ]; then
  mkdir -p "$(dirname "$KEYSTORE")"
  cp "$LEGACY_KEYSTORE" "$KEYSTORE"
fi

if [ ! -f "$KEYSTORE" ]; then
  mkdir -p "$(dirname "$KEYSTORE")"
  keytool -genkeypair -noprompt \
    -keystore "$KEYSTORE" \
    -storepass "$KEYSTORE_PASS" -keypass "$KEY_PASS" \
    -alias "$KEY_ALIAS" -keyalg RSA -keysize 2048 -validity 10000 \
    -dname "CN=Taildrop,O=Taildrop,C=US" >/dev/null 2>&1
fi

APK="$OUT/taildrop-${ABI}.apk"
FINAL_APK="$ANDROID_OUT/taildrop-${ABI}.apk"
"$BUILD_TOOLS/apksigner" sign \
  --ks "$KEYSTORE" \
  --ks-key-alias "$KEY_ALIAS" \
  --ks-pass "pass:$KEYSTORE_PASS" \
  --key-pass "pass:$KEY_PASS" \
  --out "$APK" "$OUT/aligned.apk"
"$BUILD_TOOLS/apksigner" verify "$APK"
"$BUILD_TOOLS/zipalign" -c -P 16 4 "$APK"

cp "$APK" "$FINAL_APK"
echo "Built APK: $FINAL_APK"

if [ "$INSTALL" -eq 0 ]; then
  exit 0
fi
echo "Installing and launching $APP_ID..."
adb install -r "$FINAL_APK"
adb shell am start -n "$APP_ID/$ACTIVITY"
