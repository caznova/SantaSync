#!/usr/bin/env bash
# Builds macos/build/SsyncMac.app: the SwiftUI app (menu bar extra + Vault Browser window) plus the
# ssync-mac-daemon helper.
#
# Usage: macos/scripts/build-app.sh [--debug] [--skip-daemon]
#   --debug        build both parts in debug mode
#   --skip-daemon  reuse the configured Cargo target's <profile>/ssync-mac-daemon
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MACOS_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_DIR="$(cd "$MACOS_DIR/.." && pwd)"
APP_PKG="$MACOS_DIR/SsyncMacApp"
BUILD_DIR="$MACOS_DIR/build"
APP="$BUILD_DIR/SsyncMac.app"

PROFILE="release"
SKIP_DAEMON=0
for arg in "$@"; do
  case "$arg" in
    --debug) PROFILE="debug" ;;
    --skip-daemon) SKIP_DAEMON=1 ;;
    -h|--help) sed -n '2,8p' "$0"; exit 0 ;;
    *) echo "unknown option: $arg" >&2; exit 2 ;;
  esac
done

CARGO="${CARGO:-$HOME/.cargo/bin/cargo}"
if [[ ! -x "$CARGO" ]]; then CARGO="$(command -v cargo || true)"; fi

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$REPO_DIR/Cargo.toml" | head -n 1)"
VERSION="${VERSION:-0.1.0}"

cd "$REPO_DIR"

# 1. Rust helper
if [[ "$SKIP_DAEMON" -eq 0 ]]; then
  if [[ ! -f "$MACOS_DIR/Cargo.toml" ]]; then
    echo "error: $MACOS_DIR/Cargo.toml not found; the ssync-mac-daemon crate is missing" >&2
    exit 1
  fi
  if [[ -z "$CARGO" ]]; then
    echo "error: cargo not found (looked in \$HOME/.cargo/bin and PATH)" >&2
    exit 1
  fi
  echo "==> Building ssync-mac-daemon ($PROFILE)"
  CARGO_FLAGS=(build --manifest-path "$MACOS_DIR/Cargo.toml")
  [[ "$PROFILE" == "release" ]] && CARGO_FLAGS+=(--release)
  "$CARGO" "${CARGO_FLAGS[@]}"
fi
TARGET_DIR=""
if [[ -n "$CARGO" && -f "$MACOS_DIR/Cargo.toml" ]]; then
  TARGET_DIR="$("$CARGO" metadata --format-version 1 --no-deps --manifest-path "$MACOS_DIR/Cargo.toml" \
    | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
fi
if [[ -n "$TARGET_DIR" ]]; then
  DAEMON_BIN="$TARGET_DIR/$PROFILE/ssync-mac-daemon"
else
  DAEMON_BIN="$MACOS_DIR/target/$PROFILE/ssync-mac-daemon"
fi
if [[ ! -x "$DAEMON_BIN" ]]; then
  echo "error: $DAEMON_BIN was not built" >&2
  exit 1
fi
# Consume the full scanner output so grep cannot close the pipe early under pipefail.
# Scanner errors are not proof of a clean helper: fail closed on errors or a marker.
MARKER_SCAN=""
ICON_TMP=""
cleanup() {
  [[ -z "$MARKER_SCAN" ]] || rm -f "$MARKER_SCAN"
  [[ -z "$ICON_TMP" ]] || rm -rf "$ICON_TMP"
  return 0
}
trap cleanup EXIT
MARKER_SCAN="$(mktemp "${TMPDIR:-/tmp}/ssync-marker-scan.XXXXXX")"
if ! strings "$DAEMON_BIN" >"$MARKER_SCAN"; then
  echo "error: could not inspect $DAEMON_BIN for test fixture symbols" >&2
  exit 1
fi
if grep -Fq "SSYNC_MAC_TEST_DIAL_DIR" "$MARKER_SCAN"; then
  echo "error: $DAEMON_BIN contains test fixture symbol SSYNC_MAC_TEST_DIAL_DIR; refusing to package fixture-enabled helper" >&2
  exit 1
fi

# 2. SwiftUI app
echo "==> Building SsyncMacApp ($PROFILE)"
swift build -c "$PROFILE" --package-path "$APP_PKG"
SWIFT_BIN_DIR="$(swift build -c "$PROFILE" --package-path "$APP_PKG" --show-bin-path)"
APP_BIN="$SWIFT_BIN_DIR/SsyncMacApp"
VIDEO_THUMB_BIN="$SWIFT_BIN_DIR/ssync-video-thumb"
if [[ ! -x "$APP_BIN" ]]; then
  echo "error: $APP_BIN was not built" >&2
  exit 1
fi
if [[ ! -x "$VIDEO_THUMB_BIN" ]]; then
  echo "error: $VIDEO_THUMB_BIN was not built" >&2
  exit 1
fi

# 3. Bundle
echo "==> Assembling $APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$APP_BIN" "$APP/Contents/MacOS/SsyncMacApp"
cp "$DAEMON_BIN" "$APP/Contents/MacOS/ssync-mac-daemon"
cp "$VIDEO_THUMB_BIN" "$APP/Contents/MacOS/ssync-video-thumb"
chmod 755 "$APP/Contents/MacOS/SsyncMacApp" "$APP/Contents/MacOS/ssync-mac-daemon" "$APP/Contents/MacOS/ssync-video-thumb"

echo "==> Generating AppIcon.icns"
ICON_TMP="$(mktemp -d "${TMPDIR:-/tmp}/ssync-icon.XXXXXX")"
swift "$SCRIPT_DIR/generate-icon.swift" "$ICON_TMP/AppIcon.iconset"
iconutil -c icns "$ICON_TMP/AppIcon.iconset" -o "$APP/Contents/Resources/AppIcon.icns"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>sSync</string>
  <key>CFBundleExecutable</key>
  <string>SsyncMacApp</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIdentifier</key>
  <string>io.acaz.ssync.mac</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>sSync</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSApplicationCategoryType</key>
  <string>public.app-category.utilities</string>
  <key>LSMinimumSystemVersion</key>
  <string>15.0</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSFaceIDUsageDescription</key>
  <string>sSync uses Touch ID to unlock your encrypted vault without typing the password.</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSHumanReadableCopyright</key>
  <string>sSync</string>$(if [[ -n "${SSYNC_PRIVATE_DEFAULT_URL:-}" ]]; then printf '\n  <key>SSYNCDefaultServerURL</key>\n  <string>%s</string>' "${SSYNC_PRIVATE_DEFAULT_URL}"; fi)
</dict>
</plist>
PLIST
plutil -lint "$APP/Contents/Info.plist" >/dev/null

# 4. Ad-hoc signature (sign the helpers first, then the bundle)
echo "==> Signing (ad-hoc)"
codesign --force --sign - "$APP/Contents/MacOS/ssync-video-thumb"
codesign --force --sign - "$APP/Contents/MacOS/ssync-mac-daemon"
codesign --force --deep --sign - "$APP"
codesign --verify --deep --strict "$APP"

echo "==> Done: $APP"
