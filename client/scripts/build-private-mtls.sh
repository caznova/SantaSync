#!/usr/bin/env bash
# Build private mTLS-enabled sSync client artifacts while keeping non-mTLS hosts
# (other HTTPS servers without mTLS and LAN/VPN HTTP hosts) 100% unlocked & editable.
#
# Usage:
#   ./scripts/build-private-mtls.sh \
#     --cert /path/to/client.crt \
#     --key /path/to/client.key \
#     [--ca /path/to/extra-ca.pem] \
#     [--hosts "vault.example.com"] \
#     [--default-url "https://vault.example.com:8443"] \
#     [cli|macos|ios|android|windows]
#
# Notes:
# - Notracked source files are modified: credentials are read by `crates/ssync-net/build.rs`
#   at compile time via environment variables.
# - `--hosts` scopes which HTTPS host(s) receive the embedded client certificate.
#   Any other HTTPS or HTTP host entered by the user connects normally without client auth!
#   If `--hosts` is omitted, any HTTPS host requesting a client cert receives it, with
#   automatic fallback to standard no-client-auth TLS for hosts without mTLS.
# - `--default-url` pre-fills an empty Setup Server URL field as a convenience default,
#   never locking or disabling user edits.
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_DIR"

CERT_FILE=""
KEY_FILE=""
CA_FILE=""
MTLS_HOSTS=""
DEFAULT_URL=""
TARGETS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --cert) CERT_FILE="$2"; shift 2 ;;
    --key) KEY_FILE="$2"; shift 2 ;;
    --ca) CA_FILE="$2"; shift 2 ;;
    --hosts) MTLS_HOSTS="$2"; shift 2 ;;
    --default-url) DEFAULT_URL="$2"; shift 2 ;;
    cli|macos|ios|android|windows) TARGETS+=("$1"); shift ;;
    -h|--help) sed -n '2,23p' "$0"; exit 0 ;;
    *) echo "error: unknown argument: $1" >&2; exit 2 ;;
  esac
done

if [[ -z "$CERT_FILE" || -z "$KEY_FILE" ]]; then
  echo "error: --cert <PEM> and --key <PEM> are required" >&2
  exit 2
fi
if [[ ! -f "$CERT_FILE" ]]; then
  echo "error: cert file not found: $CERT_FILE" >&2
  exit 1
fi
if [[ ! -f "$KEY_FILE" ]]; then
  echo "error: key file not found: $KEY_FILE" >&2
  exit 1
fi
if [[ -n "$CA_FILE" && ! -f "$CA_FILE" ]]; then
  echo "error: CA file not found: $CA_FILE" >&2
  exit 1
fi
if [[ ${#TARGETS[@]} -eq 0 ]]; then
  TARGETS=("cli" "macos")
fi

export SSYNC_PRIVATE_MTLS_CERT_FILE="$(cd "$(dirname "$CERT_FILE")" && pwd)/$(basename "$CERT_FILE")"
export SSYNC_PRIVATE_MTLS_KEY_FILE="$(cd "$(dirname "$KEY_FILE")" && pwd)/$(basename "$KEY_FILE")"
if [[ -n "$CA_FILE" ]]; then
  export SSYNC_PRIVATE_MTLS_CA_FILE="$(cd "$(dirname "$CA_FILE")" && pwd)/$(basename "$CA_FILE")"
fi
if [[ -n "$MTLS_HOSTS" ]]; then
  export SSYNC_PRIVATE_MTLS_HOSTS="$MTLS_HOSTS"
fi
if [[ -n "$DEFAULT_URL" ]]; then
  export SSYNC_PRIVATE_DEFAULT_URL="$DEFAULT_URL"
fi

CARGO="${CARGO:-$HOME/.cargo/bin/cargo}"
if [[ ! -x "$CARGO" ]]; then CARGO="$(command -v cargo)"; fi

for target in "${TARGETS[@]}"; do
  case "$target" in
    cli)
      echo "==> Building private-mTLS ssync CLI (non-mTLS hosts remain unlocked)"
      "$CARGO" build --release -p ssync-cli
      ;;
    macos)
      echo "==> Building private-mTLS SsyncMac.app (non-mTLS hosts remain unlocked)"
      ./macos/scripts/build-app.sh
      ;;
    ios)
      echo "==> Building private-mTLS iOS XCFramework & Xcode project (non-mTLS hosts remain unlocked)"
      ./ios/scripts/build-ios-libs.sh
      python3 ios/scripts/generate-xcodeproj.py
      if [[ -n "$DEFAULT_URL" ]]; then
        /usr/libexec/PlistBuddy -c "Delete :SSYNCDefaultServerURL" ios/SsyncIOSApp/SsyncIOS/Info.plist 2>/dev/null || true
        /usr/libexec/PlistBuddy -c "Add :SSYNCDefaultServerURL string $DEFAULT_URL" ios/SsyncIOSApp/SsyncIOS/Info.plist
        echo "note: remember to git checkout ios/SsyncIOSApp/SsyncIOS/Info.plist after archiving IPA"
      fi
      ;;
    android)
      echo "==> Building private-mTLS Android native libs & release APK (non-mTLS hosts remain unlocked)"
      ./scripts/build-android-libs.sh
      (cd android && ./gradlew :app:assembleRelease)
      ;;
    windows)
      echo "==> Building private-mTLS Windows daemon & WPF app (non-mTLS hosts remain unlocked)"
      "$CARGO" build --release --manifest-path windows/Cargo.toml -p ssync-win-daemon
      dotnet build -c Release windows/SsyncWinApp/SsyncWinApp.sln
      ;;
  esac
done

echo "==> Private mTLS build complete (hosts=[${MTLS_HOSTS:-*}], default_url=[${DEFAULT_URL:-none}], non-mTLS hosts unlocked)"
