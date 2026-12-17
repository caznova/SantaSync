#!/bin/bash
# Build the disposable fixture and XCTest runner. This script never runs GUI tests.
set -euo pipefail
umask 077
here=$(cd "$(dirname "$0")" && pwd)
package=$(dirname "$here")
parent=$(cd "${1:-${TMPDIR:-/tmp}}" && pwd -P)
root=$(mktemp -d "$parent/ssync-recovery-ui.XXXXXXXX")
printf 'Recovery UI fixture root: %s\n' "$root"
exec > >(tee "$root/build.log") 2>&1

# The helper is linked into the fixture executable as `__TEXT,__ssync_helper`. The app runs that text
# from its own signed image and no file, so the helper that runs is covered by the verified CDHash.
swift_args=(--package-path "$package" --scratch-path "$root/swift-build" -Xswiftc -DSSYNC_RECOVERY_UI_FIXTURE
    -Xlinker -sectcreate -Xlinker __TEXT -Xlinker __ssync_helper -Xlinker "$here/recovery-fixture.py")
shipping_args=(--package-path "$package" --scratch-path "$root/shipping-build" -c release)
swift build "${swift_args[@]}" --product SsyncMacApp
swift build "${shipping_args[@]}" --product SsyncMacApp
bin=$(swift build "${swift_args[@]}" --show-bin-path)
shipping_bin=$(swift build "${shipping_args[@]}" --show-bin-path)
app="$root/sSync Recovery Fixture.app"
mkdir -p "$app/Contents/MacOS"
cp "$bin/SsyncMacApp" "$app/Contents/MacOS/SsyncMacApp"
# Compile-time proof that the fixture cannot leak host network path updates into its exact helper
# audit: the fail-closed provider refuses `set_network_class`, so the app must not contain the monitor.
network_monitor_hits() { # binary pattern command [argument...]: matching output lines, or fail if the command fails
    local binary=$1 pattern=$2
    shift 2
    local out
    out=$("$@" "$binary") || { printf 'Cannot inspect %s with %s\n' "$binary" "$1" >&2; return 1; }
    printf '%s\n' "$out" | grep -c -e "$pattern" || true
}
binary="$app/Contents/MacOS/SsyncMacApp"
label=$(network_monitor_hits "$binary" 'io.acaz.ssync.network-path' /usr/bin/strings -a)
symbols=$(network_monitor_hits "$binary" 'NWPathMonitor' /usr/bin/nm -u)
linked=$(network_monitor_hits "$binary" '/Network.framework/' /usr/bin/otool -L)
if [[ $label != 0 || $symbols != 0 || $linked != 0 ]]; then
    printf 'Recovery fixture app still contains the host network monitor (label=%s symbols=%s linked=%s)\n' \
        "$label" "$symbols" "$linked" >&2
    exit 1
fi
printf 'Recovery fixture app omits NWPathMonitor and Network.framework; the provider refuses set_network_class.\n'
touch "$root/recovery-fixture-root"
/usr/bin/plutil -create xml1 "$app/Contents/Info.plist"
/usr/bin/plutil -insert CFBundleIdentifier -string "io.acaz.ssync.recovery-ui-fixture.$(/usr/bin/uuidgen)" "$app/Contents/Info.plist"
/usr/bin/plutil -insert CFBundleExecutable -string SsyncMacApp "$app/Contents/Info.plist"
/usr/bin/plutil -insert CFBundleName -string 'sSync Recovery Fixture' "$app/Contents/Info.plist"
/usr/bin/plutil -insert CFBundlePackageType -string APPL "$app/Contents/Info.plist"
/usr/bin/plutil -insert LSUIElement -bool YES "$app/Contents/Info.plist"
/usr/bin/codesign --force --sign - "$app"
/usr/bin/codesign --verify --strict "$app"
# Binary separation against a standard release build, and the record the runner binds: the fixture
# carries the Recovery wiring, links none of Network, Security, LocalAuthentication or
# ServiceManagement, names nothing of the Keychain, login-item, path-monitor or standard-defaults
# code, and embeds exactly the committed helper; the release build is the reverse. Nothing is launched.
/usr/bin/python3 "$here/check-recovery-fixture.py" "$root" "$shipping_bin/SsyncMacApp"
# The signed bundle's code directory hash (covers the executable, with the helper inside it, and
# Info.plist) is the fixture's provenance: the runner starts only a bundle and process with this hash.
cdhash=$(/usr/bin/plutil -extract cdhash raw "$root/recovery-binary-proof.json")
[[ $cdhash =~ ^[0-9a-f]{40}$ ]] || { printf 'Cannot read the fixture CDHash\n' >&2; exit 1; }
helper_sha256=$(/usr/bin/python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["sha256"]["recovery-fixture.py"])' \
    "$root/recovery-binary-proof.json")
[[ $helper_sha256 =~ ^[0-9a-f]{64}$ ]] || { printf 'Cannot read the embedded helper digest\n' >&2; exit 1; }

xcodebuild build-for-testing -project "$here/QueueUI.xcodeproj" -scheme QueueUI \
    -destination "platform=macOS,arch=$(uname -m)" -derivedDataPath "$root/derived" \
    -parallel-testing-enabled NO -only-testing:QueueUITests/RecoveryUITests
# Bind the standalone XCTest runner to this exact disposable app bundle.
runs=("$root/derived/Build/Products/"*.xctestrun)
[[ ${#runs[@]} -eq 1 && -f ${runs[0]} ]]
/usr/bin/plutil -insert QueueUITests.EnvironmentVariables.SSYNC_RECOVERY_UI_ROOT -string "$root" "${runs[0]}"
/usr/bin/plutil -insert QueueUITests.EnvironmentVariables.SSYNC_RECOVERY_UI_CDHASH -string "$cdhash" "${runs[0]}"
/usr/bin/plutil -insert QueueUITests.EnvironmentVariables.SSYNC_RECOVERY_UI_HELPER_SHA256 -string "$helper_sha256" "${runs[0]}"
printf 'Fixture CDHash: %s\n' "$cdhash"
printf 'Embedded helper SHA-256: %s\n' "$helper_sha256"
printf 'Pointer input is refused by default: XCTest cannot address a click to a process, so the last ownership check and the event are not atomic.\n'
printf 'Only the operator of a separately verified safe GUI session may accept that, by setting SSYNC_UI_POINTER_RESIDUAL in the runner as Recovery.md describes. This script never does.\n'
printf 'XCTest run configuration: %s\n' "${runs[0]}"
printf 'Build-only preparation complete: %s\n' "$root"
