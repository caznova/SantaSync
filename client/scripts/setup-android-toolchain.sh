#!/usr/bin/env bash
# Installs the Android build toolchain for the current user on macOS arm64. No sudo. Safe to re-run.
# Running it accepts the Android SDK licences on behalf of the user.
# Versions and checksums were read from the vendors' own metadata on 2026-11-24.
set -euo pipefail

[ "$(uname -sm)" = "Darwin arm64" ] || { echo "this script supports macOS arm64 only" >&2; exit 1; }

OPT="${SSYNC_ANDROID_OPT:-$HOME/.local/opt/ssync-android}"
SDK="${ANDROID_HOME:-$HOME/Library/Android/sdk}"
ENV_FILE="${SSYNC_ENV_FILE:-$HOME/work/sSync-client-work/env.sh}"
DL="$OPT/downloads"

JDK_URL="https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_aarch64_mac_hotspot_21.0.13.1_2.tar.gz"
JDK_SHA="48067f2b7c958ed104a9d8a5749be7d25220b0a356b4d2d1bcfaab3e16ad0b14"
CLT_URL="https://dl.google.com/android/repository/commandlinetools-mac_arm64-15859902_latest.zip"
CLT_SHA="835b62a26162b229b441d1f6d4680383815a270809eb33522c0d480fa5002c4e"
GRADLE_VERSION="9.6.0"
GRADLE_URL="https://services.gradle.org/distributions/gradle-${GRADLE_VERSION}-bin.zip"
GRADLE_SHA="bbaeb2fef8710818cf0e261201dab964c572f92b942812df0c3620d62a529a01"
SDK_PACKAGES=("platform-tools" "platforms;android-36" "build-tools;36.0.0" "ndk;28.2.13676358")
NDK_VERSION="28.2.13676358"
CARGO_NDK_VERSION="4.1.2"
RUST_TARGETS=(aarch64-linux-android x86_64-linux-android)

mkdir -p "$OPT" "$DL" "$SDK" "$(dirname "$ENV_FILE")"

# fetch <url> <sha256> <file>: download unless a file with the right checksum is already there
fetch() {
  local url="$1" sha="$2" out="$3"
  if [ -f "$out" ] && [ "$(shasum -a 256 "$out" | cut -d' ' -f1)" = "$sha" ]; then return 0; fi
  echo "downloading $(basename "$out")"
  curl -fL --retry 3 --retry-delay 5 -sS -o "$out.part" "$url"
  local got; got="$(shasum -a 256 "$out.part" | cut -d' ' -f1)"
  [ "$got" = "$sha" ] || { echo "checksum mismatch for $url: got $got" >&2; rm -f "$out.part"; exit 1; }
  mv "$out.part" "$out"
}

JAVA_HOME="$OPT/jdk/Contents/Home"
if [ ! -x "$JAVA_HOME/bin/java" ]; then
  fetch "$JDK_URL" "$JDK_SHA" "$DL/jdk.tar.gz"
  rm -rf "$OPT/jdk" && mkdir -p "$OPT/jdk"
  tar -xzf "$DL/jdk.tar.gz" -C "$OPT/jdk" --strip-components=1
fi
export JAVA_HOME

GRADLE_HOME="$OPT/gradle-$GRADLE_VERSION"
if [ ! -x "$GRADLE_HOME/bin/gradle" ]; then
  fetch "$GRADLE_URL" "$GRADLE_SHA" "$DL/gradle.zip"
  unzip -q -o "$DL/gradle.zip" -d "$OPT"
fi

SDKMANAGER="$SDK/cmdline-tools/latest/bin/sdkmanager"
if [ ! -x "$SDKMANAGER" ]; then
  fetch "$CLT_URL" "$CLT_SHA" "$DL/cmdline-tools.zip"
  tmp="$(mktemp -d)"
  unzip -q "$DL/cmdline-tools.zip" -d "$tmp"
  mkdir -p "$SDK/cmdline-tools"
  rm -rf "$SDK/cmdline-tools/latest"
  mv "$tmp/cmdline-tools" "$SDK/cmdline-tools/latest"
  rm -rf "$tmp"
fi

echo "accepting SDK licences and installing: ${SDK_PACKAGES[*]}"
set +o pipefail
yes | "$SDKMANAGER" --sdk_root="$SDK" --licenses >/dev/null
set -o pipefail
"$SDKMANAGER" --sdk_root="$SDK" "${SDK_PACKAGES[@]}" >/dev/null

export PATH="$HOME/.cargo/bin:$PATH"
rustup target add "${RUST_TARGETS[@]}"
if ! cargo ndk --version 2>/dev/null | grep -q "$CARGO_NDK_VERSION"; then
  cargo install cargo-ndk --version "$CARGO_NDK_VERSION" --locked
fi

cat > "$ENV_FILE" <<EOF
# Written by sSync-client/scripts/setup-android-toolchain.sh. Source it before building the Android app.
export JAVA_HOME="$JAVA_HOME"
export ANDROID_HOME="$SDK"
export ANDROID_SDK_ROOT="$SDK"
export ANDROID_NDK_HOME="$SDK/ndk/$NDK_VERSION"
export PATH="\$HOME/.cargo/bin:\$JAVA_HOME/bin:$GRADLE_HOME/bin:$SDK/platform-tools:$SDK/cmdline-tools/latest/bin:\$PATH"
EOF

# shellcheck disable=SC1090
source "$ENV_FILE"
echo "--- installed"
java -version 2>&1 | head -1
gradle --version 2>/dev/null | grep -E "^Gradle " || { echo "gradle did not run" >&2; exit 1; }
[ -d "$ANDROID_NDK_HOME" ] || { echo "NDK missing at $ANDROID_NDK_HOME" >&2; exit 1; }
"$SDKMANAGER" --sdk_root="$SDK" --list_installed 2>/dev/null | grep -E "platform-tools|platforms;|build-tools;|ndk;" || true
rustup target list --installed | grep android
cargo ndk --version
echo "env file: $ENV_FILE"
