#!/bin/bash
set -euo pipefail
umask 077
test_class=${2:-QueueUITests}
case $test_class in
QueueUITests | VisibleWindowQueueUITests) ;;
*) printf 'Unknown Queue UI test class: %s\n' "$test_class" >&2; exit 2 ;;
esac
here=$(cd "$(dirname "$0")" && pwd -P)
package=$(dirname "$here")
parent=$(cd "${1:-${TMPDIR:-/tmp}}" && pwd -P)
root=$(mktemp -d "$parent/ssync-queue-ui.XXXXXXXX")
printf 'Queue fixture evidence: %s\n' "$root"

run_check() {
    local name=$1 status=0
    shift
    "$@" > "$root/$name.log" 2>&1 || status=$?
    printf '%s\n' "$status" > "$root/$name.exit"
    printf '%s: %s (%s/%s.log)\n' "$name" "$status" "$root" "$name"
    return "$status"
}

# The helper is linked into the fixture executable as `__TEXT,__ssync_helper`. The app runs that text
# from its own signed image and no file, so the helper that runs is covered by the verified CDHash.
fixture_args=(--package-path "$package" --scratch-path "$root/fixture-build" -Xswiftc -DSSYNC_QUEUE_UI_FIXTURE
    -Xlinker -sectcreate -Xlinker __TEXT -Xlinker __ssync_helper -Xlinker "$here/queue-fixture.py")
shipping_args=(--package-path "$package" --scratch-path "$root/shipping-build" -c release)
run_check fixture-build swift build "${fixture_args[@]}" --product SsyncMacApp
run_check shipping-build swift build "${shipping_args[@]}" --product SsyncMacApp
fixture_bin=$(swift build "${fixture_args[@]}" --show-bin-path)
shipping_bin=$(swift build "${shipping_args[@]}" --show-bin-path)
app="$root/sSync UI Fixture.app"
mkdir -p "$app/Contents/MacOS"
cp "$fixture_bin/SsyncMacApp" "$app/Contents/MacOS/SsyncMacApp"
/usr/bin/plutil -create xml1 "$app/Contents/Info.plist"
/usr/bin/plutil -insert CFBundleIdentifier -string "io.acaz.ssync.queue-ui-fixture.$(/usr/bin/uuidgen)" "$app/Contents/Info.plist"
/usr/bin/plutil -insert CFBundleExecutable -string SsyncMacApp "$app/Contents/Info.plist"
/usr/bin/plutil -insert CFBundleName -string 'sSync UI Fixture' "$app/Contents/Info.plist"
/usr/bin/plutil -insert CFBundlePackageType -string APPL "$app/Contents/Info.plist"
/usr/bin/plutil -insert LSUIElement -bool YES "$app/Contents/Info.plist"
run_check sign-fixture /usr/bin/codesign --force --sign - "$app"
run_check binary-separation /usr/bin/python3 "$here/check-queue-fixture.py" "$root" "$shipping_bin/SsyncMacApp"
cdhash=$(/usr/bin/plutil -extract cdhash raw "$root/queue-binary-proof.json")
[[ $cdhash =~ ^[0-9a-f]{40}$ ]]

run_check runner-build xcodebuild build-for-testing \
    -project "$here/QueueUI.xcodeproj" -scheme QueueUI -destination "platform=macOS,arch=$(uname -m)" \
    -derivedDataPath "$root/derived" -parallel-testing-enabled NO
runs=("$root/derived/Build/Products/"*.xctestrun)
[[ ${#runs[@]} -eq 1 && -f ${runs[0]} ]]
/usr/bin/plutil -insert QueueUITests.EnvironmentVariables.SSYNC_UI_TEST_ROOT -string "$root" "${runs[0]}"
/usr/bin/plutil -insert QueueUITests.EnvironmentVariables.SSYNC_QUEUE_UI_CDHASH -string "$cdhash" "${runs[0]}"
printf 'Build only; no app or UI tests launched. Runner: %s\n' "${runs[0]}"
printf 'Pointer input is refused by default: XCTest cannot address a click to a process, so the last ownership check and the event are not atomic.\n'
printf 'Only the operator of a separately verified safe GUI session may accept that, by setting SSYNC_UI_POINTER_RESIDUAL in the runner as Recovery.md describes. This script never does.\n'
printf 'For a separately verified safe GUI session only: xcodebuild test-without-building -xctestrun %q -destination %q -parallel-testing-enabled NO -only-testing:QueueUITests/%s -resultBundlePath %q\n' \
    "${runs[0]}" "platform=macOS,arch=$(uname -m)" "$test_class" "$root/QueueUI.xcresult"
