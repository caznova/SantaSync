#!/usr/bin/env bash
# Release gate: build locked native inputs by default. Developer cache reuse is opt-in.
set -euo pipefail
cd "$(dirname "$0")/../.."
export PATH="$HOME/.cargo/bin:$PATH"
# A host shell or CI agent may export SDKROOT (for example the CommandLineTools macOS SDK).
# SwiftPM package products are linked through swiftc, whose clang honours that variable as a
# sysroot even while targeting the iOS Simulator: '-Wincompatible-sysroot'. Build against the
# SDK xcodebuild selects, like build-ios-libs.sh already does for the Rust build.
unset SDKROOT
# Bound only commands we launch; each gets a private process group for teardown.
# A timeout remains a failing gate, never a successful body-summary fallback.
xcodebuild() { python3 ios/scripts/bounded-command.py 1200 xcodebuild "$@"; }
xcrun() { python3 ios/scripts/bounded-command.py 120 xcrun "$@"; }
DEVICE=
cached=false
mode=full
while (($#)); do
  case $1 in
    --device-id) DEVICE=${2:?missing simulator UDID}; shift ;;
    --allow-cached-native) cached=true ;;
    --sim-only) mode=sim-only ;;
    *) echo 'usage: sim-test.sh [--allow-cached-native] [--sim-only] [--device-id UDID]' >&2; exit 2 ;;
  esac
  shift
done
# Resolve only a booted simulator. Never allocate a disposable device or an XCTest clone.
if [[ ! $DEVICE ]]; then
  DEVICE=$(xcrun simctl list devices booted -j | python3 -c '
import json, sys
ids = [d["udid"] for devices in json.load(sys.stdin)["devices"].values() for d in devices
       if d["name"] == sys.argv[1] and d["state"] == "Booted"]
if len(ids) != 1: sys.exit("Expected one booted simulator of the requested name; specify --device-id")
print(ids[0])' "${SSYNC_SIM_NAME:-iPhone 17 Pro}")
fi
native() {
  if [[ $mode == sim-only ]]; then ./ios/scripts/build-ios-libs.sh --sim-only "$@"; else ./ios/scripts/build-ios-libs.sh "$@"; fi
}
fingerprint=$(native --print-fingerprint)
verified() {
  python3 - "$fingerprint" "$mode" <<'PY'
import hashlib, json, sys
from pathlib import Path
build = Path('ios/build')
slices = {'macos-arm64', 'ios-arm64-simulator'}
if sys.argv[2] == 'full': slices.add('ios-arm64')
paths = {f'SsyncIOSFFI.xcframework/{s}/libssync_ios.a': build for s in slices}
paths.update({f'Generated/{s}.swift': Path('ios/SsyncIOSKit/Sources/SsyncBindings') for s in ('ssync_ffi', 'ssync_ios')})
try:
    m = json.loads((build / 'SsyncIOSFFI.provenance.json').read_bytes())
    ok = (m['input_fingerprint'] == sys.argv[1] and m['mode'] == sys.argv[2]
          and m['libsqlite3_flags'] == '-DSQLCIPHER_OMIT_LOG -DSQLCIPHER_OMIT_LOG_DEVICE'
          and set(m['slices']) == slices and set(m['sha256']) == paths.keys())
    ok &= {p.name for p in Path('ios/SsyncIOSKit/Sources/SsyncBindings/Generated').glob('*.swift')} == {'ssync_ffi.swift', 'ssync_ios.swift'}
    for name, base in paths.items():
        h = hashlib.sha256()
        with (base / name).open('rb') as f:
            for block in iter(lambda: f.read(1024*1024), b''): h.update(block)
        ok &= h.hexdigest() == m['sha256'][name]
except (OSError, ValueError, TypeError, KeyError): ok = False
sys.exit(0 if ok else 1)
PY
}
if ! $cached || ! verified; then native; verified; fi

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
FIX=${SSYNC_BINDING_FIXTURE:-$CARGO_TARGET_DIR/debug/examples/binding_fixture}
fixture_current() {
  [[ -x $FIX ]] || return 1
  # For a sibling worktree's Cargo product check its own source mtimes AND compare
  # inputs byte-for-byte. A fresh git checkout has arbitrarily new source mtimes.
  python3 - "$FIX" <<'PY'
import filecmp, sys
from pathlib import Path
exe = Path(sys.argv[1]).resolve()
if exe.parts[-4:] != ('target', 'debug', 'examples', 'binding_fixture'): sys.exit(1)
origin = exe.parents[3]
def inputs(root):
    return {Path('Cargo.lock'), Path('Cargo.toml')} | {p.relative_to(root) for p in (root/'crates').rglob('*') if p.is_file()}
local = Path.cwd()
paths = inputs(local)
if not (origin/'Cargo.lock').is_file(): sys.exit(1)
ok = paths == inputs(origin) and all((origin/p).stat().st_mtime_ns <= exe.stat().st_mtime_ns and
    (origin == local or filecmp.cmp(local/p, origin/p, shallow=False)) for p in paths)
sys.exit(0 if ok else 1)
PY
}
python3 ios/scripts/generate-xcodeproj.py
if ! $cached || ! fixture_current; then
  cargo build --offline --locked -p ssync-ffi --example binding_fixture
  FIX="$CARGO_TARGET_DIR/debug/examples/binding_fixture"
fi

WORK=; PICKER_DIR=; ITEST_RUN=; tests_started=false; gate_complete=false; pre=; empty=; audit=; durable=; queue=; peer=
RESULT_BUNDLE=${SSYNC_RESULT_BUNDLE_PATH:-}
PHOTO_RESULT_BUNDLE=
test_result_args=()
if [[ $RESULT_BUNDLE ]]; then
  [[ $RESULT_BUNDLE == /* && $RESULT_BUNDLE == *.xcresult && ! -e $RESULT_BUNDLE ]] || {
    echo 'SSYNC_RESULT_BUNDLE_PATH must be an unused absolute .xcresult path' >&2; exit 2;
  }
  mkdir -p "$(dirname "$RESULT_BUNDLE")"
  case "$RESULT_BUNDLE/" in "$PWD/ios/build/"*) echo 'Result bundle must be outside reused DerivedData' >&2; exit 2;; esac
  PHOTO_RESULT_BUNDLE="${RESULT_BUNDLE%.xcresult}-photo-cleanup.xcresult"
  [[ ! -e $PHOTO_RESULT_BUNDLE ]] || { echo "Cleanup result bundle already exists: $PHOTO_RESULT_BUNDLE" >&2; exit 2; }
  test_result_args=(-resultBundlePath "$RESULT_BUNDLE")
fi
cleanup() {
  local status=$?
  # A shell interruption/parse error must not inherit a preceding command's 0.
  $gate_complete || status=1
  trap '' HUP INT TERM PIPE
  set +e
  # Release every reader before waiting for any one TempDir destructor.
  [[ ! $pre ]] || { printf '\n' >&3; exec 3>&-; }
  [[ ! $empty ]] || { printf '\n' >&4; exec 4>&-; }
  [[ ! $audit ]] || { printf '\n' >&5; exec 5>&-; }
  [[ ! $durable ]] || { printf '\n' >&6; exec 6>&-; }
  [[ ! $queue ]] || { printf '\n' >&7; exec 7>&-; }
  [[ ! $peer ]] || kill -TERM "$peer" 2>/dev/null
  for ((i=0;i<20;i++)); do
    alive=false
    for pid in $pre $empty $audit $durable $queue $peer; do kill -0 "$pid" 2>/dev/null && alive=true; done
    $alive || break
    sleep .1
  done
  for pid in $pre $empty $audit $durable $queue $peer; do
    if kill -0 "$pid" 2>/dev/null; then kill -TERM "$pid" 2>/dev/null; fi
    wait "$pid" 2>/dev/null
  done
  if [[ -n $PICKER_DIR && -d $PICKER_DIR && ${PICKER_DIR##*/} == SsyncUITest.* ]]; then
    rm -rf -- "$PICKER_DIR"
  fi
  if [[ $ITEST_RUN ]]; then
    # XCTest can reinstall the app under a new data-container UUID. Resolve it again.
    local home
    if home=$(xcrun simctl get_app_container "$DEVICE" io.acaz.ssync.ios data) && [[ -d $home ]]; then
      # Teardown normally retires this journal. On interruption run the same scoped
      # cleanup (including SpringBoard's Delete prompt) with a bounded host wait.
      # On failure the seeding process could still be entering its transaction;
      # relaunch the cleanup route even if its journal is not yet visible here.
      if $tests_started && [[ $status != 0 || -e "$home/Library/Application Support/UITestPhotoIDs.json" ]]; then
        python3 - "${sim_args[@]}" <<'PY' || status=1
import os, subprocess, sys
cleanup_result = (['-resultBundlePath', os.environ['SSYNC_PHOTO_RESULT_BUNDLE']]
                  if os.environ.get('SSYNC_PHOTO_RESULT_BUNDLE') else [])
subprocess.run([sys.executable, 'ios/scripts/bounded-command.py', '75',
    'xcodebuild', 'test-without-building', *sys.argv[1:], *cleanup_result,
    '-collect-test-diagnostics', 'never',
    '-only-testing:SsyncIOSUITests/SsyncIOSUITests/testCleanupTrackedPhotos'], check=True)
PY
      fi
      rm -rf "$home/tmp/UITestPhotoInputs"
      rm -rf "$home/tmp/ssync-itests-$ITEST_RUN" "$home/Library/Application Support/ssync-itests-$ITEST_RUN"
    fi
  fi
  [[ ! $WORK ]] || rm -rf "$WORK"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
WORK=$(mktemp -d "${TMPDIR:-/tmp}/ssync-fixture.XXXXXXXX")
spawn() {
  local name=$1 fd=$2; shift 2
  mkdir "$WORK/tmp-$name"
  mkfifo "$WORK/$name.in"
  TMPDIR="$WORK/tmp-$name" "$FIX" "$@" 3>&- 4>&- 5>&- 6>&- 7>&- <"$WORK/$name.in" >"$WORK/$name.log" 2>&1 &
  printf -v "$name" '%s' "$!"
  case $fd in
    3) exec 3>"$WORK/$name.in";; 4) exec 4>"$WORK/$name.in";; 5) exec 5>"$WORK/$name.in";;
    6) exec 6>"$WORK/$name.in";; 7) exec 7>"$WORK/$name.in";;
  esac
}
handshake() {
  local name=$1 lines=$2 pid=${!1}
  for ((i=0;i<300;i++)); do
    if ! kill -0 "$pid" 2>/dev/null; then echo "$name fixture exited before handshake" >&2; return 1; fi
    if [[ $(wc -l < "$WORK/$name.log") -ge $lines ]]; then return 0; fi
    sleep .2
  done
  echo "$name fixture handshake timed out" >&2; return 1
}
spawn pre 3
spawn empty 4 --empty
spawn audit 5 --empty
spawn durable 6 --empty
spawn queue 7 --empty
handshake pre 4; handshake empty 2; handshake audit 2; handshake durable 2; handshake queue 2
{ read -r upstream; read -r TEST_RUNNER_SSYNC_DURABLE_TOKEN; } <"$WORK/durable.log"
{ read -r TEST_RUNNER_SSYNC_QUEUE_URL; read -r TEST_RUNNER_SSYNC_QUEUE_TOKEN; } <"$WORK/queue.log"
# Use the same held-reply peer as the focused durable regression gate.
python3 ios/scripts/durable-reply-peer.py "$upstream" 3>&- 4>&- 5>&- 6>&- 7>&- >"$WORK/peer.log" &
peer=$!
for ((i=0;i<100;i++)); do
  [[ -s $WORK/peer.log ]] && break
  kill -0 "$peer" 2>/dev/null || { echo 'Durable reply peer exited before handshake' >&2; exit 1; }
  sleep .1
done
read -r TEST_RUNNER_SSYNC_DURABLE_PEER <"$WORK/peer.log" || { echo 'Durable reply peer handshake timed out' >&2; exit 1; }
export TEST_RUNNER_SSYNC_{DURABLE_PEER,DURABLE_TOKEN,QUEUE_URL,QUEUE_TOKEN}
echo '== five dedicated fixtures and durable reply peer ready =='
{ read -r TEST_RUNNER_SSYNC_FIXTURE_URL; read -r TEST_RUNNER_SSYNC_FIXTURE_TOKEN; read -r TEST_RUNNER_SSYNC_FIXTURE_PASSWORD; } <"$WORK/pre.log"
{ read -r TEST_RUNNER_SSYNC_EMPTY_URL; read -r TEST_RUNNER_SSYNC_EMPTY_TOKEN; } <"$WORK/empty.log"
{ read -r TEST_RUNNER_SSYNC_AUDIT_URL; read -r TEST_RUNNER_SSYNC_AUDIT_TOKEN; } <"$WORK/audit.log"
export TEST_RUNNER_SSYNC_{FIXTURE_URL,FIXTURE_TOKEN,FIXTURE_PASSWORD,EMPTY_URL,EMPTY_TOKEN,AUDIT_URL,AUDIT_TOKEN}

args=(-project ios/SsyncIOSApp/SsyncIOS.xcodeproj -scheme SsyncIOS)
if [[ -n ${IPHONEOS_DEPLOYMENT_TARGET:-} ]]; then args+=("IPHONEOS_DEPLOYMENT_TARGET=$IPHONEOS_DEPLOYMENT_TARGET"); fi
if [[ $mode == full ]]; then
  xcodebuild build "${args[@]}" -sdk iphoneos -destination 'generic/platform=iOS' CODE_SIGNING_ALLOWED=NO
fi
xcrun simctl bootstatus "$DEVICE" -b
# Isolated, visible Files provider folder for the real document picker and export.
provider=$(xcrun simctl get_app_container "$DEVICE" com.apple.DocumentsApp groups | awk -F '\t' '$1=="group.com.apple.FileProvider.LocalStorage" {print $2}')
[[ -d $provider ]] || { echo 'Local Files provider unavailable' >&2; exit 1; }
mkdir -p "$provider/File Provider Storage"
PICKER_DIR=$(mktemp -d "$provider/File Provider Storage/SsyncUITest.XXXXXXXX")
export TEST_RUNNER_SSYNC_PICKER_FOLDER="${PICKER_DIR##*/}"
# cupsfilter is absent on macOS 27 hosts. Emit the smallest standards-compliant single-page
# PDF whose only text run is the preview string PDFKit must expose as an accessibility label.
python3 - >"$PICKER_DIR/Preview.pdf" <<'PY'
import sys
stream = b'BT /F1 24 Tf 72 720 Td (sSync PDF preview) Tj ET\n'
objects = [
    b'<< /Type /Catalog /Pages 2 0 R >>',
    b'<< /Type /Pages /Kids [3 0 R] /Count 1 >>',
    b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>',
    b'<< /Length ' + str(len(stream)).encode() + b' >>\nstream\n' + stream + b'endstream',
    b'<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>',
]
out = bytearray(b'%PDF-1.4\n')
offsets = []
for number, body in enumerate(objects, 1):
    offsets.append(len(out))
    out += f'{number} 0 obj\n'.encode() + body + b'\nendobj\n'
xref = len(out)
out += f'xref\n0 {len(objects) + 1}\n'.encode() + b'0000000000 65535 f \n'
for offset in offsets:
    out += f'{offset:010d} 00000 n \n'.encode()
out += f'trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n'.encode()
sys.stdout.buffer.write(out)
PY
ffmpeg -loglevel error -f lavfi -i color=blue:s=96x64 -frames:v 1 "$WORK/AuditPhoto.jpg"
ffmpeg -loglevel error -f lavfi -i color=red:s=96x64:d=30 -vf "drawbox=color=blue:t=fill:enable='lt(mod(t,2),1)'" -pix_fmt yuv420p "$WORK/AuditVideo.mp4"
cp "$WORK/AuditVideo.mp4" "$PICKER_DIR/"
mkdir "$PICKER_DIR/Conflicts"
printf 'from document picker\n' >"$PICKER_DIR/Conflicts/notes.txt"
printf 'not a directory\n' >"$PICKER_DIR/Conflicts/Documents"
# The app scene starts its async-once slot before hosted XCTest methods run.
# A non-directory in the hosted run's staging path must block cold construction.
# Unknown children *within* staging no longer block startup (only cleanup receipts).
ITEST_RUN=$(uuidgen)
export TEST_RUNNER_SSYNC_ITEST_RUN="$ITEST_RUN"
dd="$PWD/ios/build/SimulatorTests"
# Only the Debug Simulator gate uses PhotoKit; do not ship a Photos usage request.
sim_args=("${args[@]}" -derivedDataPath "$dd" -destination "platform=iOS Simulator,id=$DEVICE" -parallel-testing-enabled NO
  GENERATE_INFOPLIST_FILE=YES 'INFOPLIST_KEY_NSPhotoLibraryUsageDescription=Create and remove the two UI test assets.')
xcodebuild build-for-testing "${sim_args[@]}"
xcrun simctl install "$DEVICE" "$dd/Build/Products/Debug-iphonesimulator/SsyncIOS.app"
container=$(xcrun simctl get_app_container "$DEVICE" io.acaz.ssync.ios data)
xcrun simctl privacy "$DEVICE" grant photos io.acaz.ssync.ios
mkdir -p "$container/tmp/UITestPhotoInputs"
cp "$WORK/AuditPhoto.jpg" "$WORK/AuditVideo.mp4" "$container/tmp/UITestPhotoInputs/"
staging="$container/tmp/ssync-itests-$ITEST_RUN/UITestDemo"
mkdir -p "$staging"
touch "$staging/ssync-share-staging"
cargo build --offline --locked --manifest-path ios/scripts/mf4-peer/Cargo.toml
tests_started=true
if [[ $PHOTO_RESULT_BUNDLE ]]; then export SSYNC_PHOTO_RESULT_BUNDLE="$PHOTO_RESULT_BUNDLE"; fi
# Xcode's post-suite simctl diagnose can hang beyond its own --timeout=600.
# Disable only verbose system diagnostics, not XCTest attachments/results, test
# timeouts, assertions, or test selection. Require the actual process exit below.
python3 ios/scripts/bounded-command.py 1200 "$CARGO_TARGET_DIR/debug/ios-mf4-peer" \
  xcodebuild test-without-building "${sim_args[@]}" "${test_result_args[@]+"${test_result_args[@]}"}" \
  -collect-test-diagnostics never
if [[ $RESULT_BUNDLE ]]; then
  # Xcode exit alone is insufficient if result finalization was interrupted.
  [[ -f "$RESULT_BUNDLE/Info.plist" ]] || { echo "Unfinalized result bundle: missing Info.plist" >&2; exit 1; }
  xcrun xcresulttool get test-results summary --path "$RESULT_BUNDLE" >"${RESULT_BUNDLE%.xcresult}-summary.json"
  xcrun xcresulttool get test-results tests --path "$RESULT_BUNDLE" >"${RESULT_BUNDLE%.xcresult}-tests.json"
fi
cmp "$PICKER_DIR/notes.txt" <(printf 'hello world\n')
cmp "$PICKER_DIR/งบประมาณ.xlsx" <(python3 -c 'import sys; sys.stdout.buffer.write(bytes([0xab])*2048)')
gate_complete=true
echo '== sim-test: all tests passed; exported bytes verified =='
