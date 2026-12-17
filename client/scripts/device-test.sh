#!/usr/bin/env bash
# Destructive only to the sSync app sandbox on the dedicated test AVD.
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH" PYTHONDONTWRITEBYTECODE=1
cd "$(dirname "$0")/.."
: "${ANDROID_NDK_HOME:?source the Android env.sh first}"
export SSYNC_DEVICE_OUT="${SSYNC_DEVICE_OUT:-$PWD/android/app/build/device-test}"
export SSYNC_SERVER_ROOT="${SSYNC_SERVER_ROOT:-/Users/acaz/projects/sSync-server}"
umask 077
mkdir -p "$SSYNC_DEVICE_OUT"
# Never remove a caller-supplied output directory. Keep evidence from consecutive runs separate.
run=$(mktemp -d "$SSYNC_DEVICE_OUT/run-XXXXXXXX")
run=$(cd "$run" && pwd)
echo "Device test output: $run"
client_sha=$(git rev-parse HEAD)
if [[ -n "${SSYNC_DEVICE_CLIENT_SHA:-}" ]]; then
  [[ "$client_sha" == "$SSYNC_DEVICE_CLIENT_SHA" ]]
  git diff --quiet HEAD --
fi
export SSYNC_DEVICE_CLIENT_SHA="$client_sha"
metadata=android/gradle/verification-metadata.xml
bindings=
collect_gradle_metadata=false
finish() {
  rc=$?
  set +e
  if $collect_gradle_metadata && [[ -f "$metadata" ]]; then
    mv "$metadata" "$run/gradle-verification-metadata.xml"
  fi
  if [[ -n "$bindings" ]]; then rm -r "$bindings"; fi
  printf '%s\n' "$rc" >"$run/exit-status"
}
trap finish EXIT
printf '%s\n' "$SSYNC_DEVICE_CLIENT_SHA" >"$run/client.sha"
git status --porcelain --untracked-files=no >"$run/tracked-status-at-start.txt"
if [[ ${SSYNC_DEVICE_REQUIRE_CLEAN:-0} == 1 ]]; then
  test -z "$(git status --porcelain)" || { echo 'Exact-pair device run requires a clean source tree' >&2; exit 1; }
fi
if [[ -n ${SSYNC_FIXTURE_SERVER_SHA256:-} ]]; then
  printf '%s  %s\n' "$SSYNC_FIXTURE_SERVER_SHA256" "$SSYNC_SERVER_ROOT/target/release/ssync-server" | shasum -a 256 -c -
fi
{
  rustc -Vv; cargo -V; cargo ndk --version; java -version; adb version; python3 --version
} >"$run/toolchain.log" 2>&1
./scripts/build-android-libs.sh >"$run/native-build.log" 2>&1
# Gradle records the artifacts of the actual invocation (including plugins),
# not every version that happens to be present in a shared Gradle cache.
if [[ -e "$metadata" ]]; then
  cp "$metadata" "$run/gradle-verification-metadata.xml"
  verification=()
else
  collect_gradle_metadata=true
  verification=(--write-verification-metadata sha256)
fi
gradle_tasks=(:app:assembleDebug :app:assembleDebugAndroidTest)
if [[ "${SSYNC_DEVICE_HOST_CHECKS:-0}" == 1 ]]; then
  gradle_tasks+=(:app:testDebugUnitTest :app:bindingIntegrationTest :app:lintDebug)
fi
if [[ ${SSYNC_DEVICE_ARCHIVE_RELEASE:-0} == 1 ]]; then gradle_tasks+=(:app:assembleRelease); fi
(cd android && ./gradlew --no-daemon --max-workers=4 -Pkotlin.compiler.execution.strategy=in-process \
  "${verification[@]+${verification[@]}}" -I ../scripts/device/dependencies.gradle \
  -Dssync.device.evidence="$run" "${gradle_tasks[@]}" :app:deviceEvidenceDependencies) >"$run/apk-build.log" 2>&1
if $collect_gradle_metadata; then
  mv "$metadata" "$run/gradle-verification-metadata.xml"
  collect_gradle_metadata=false
fi
# Install and report the same run-local APKs, even if another build starts later.
export SSYNC_DEVICE_APKS="$run/apks"
mkdir -p "$SSYNC_DEVICE_APKS"/{debug,androidTest/debug}
cp android/app/build/outputs/apk/debug/app-debug.apk "$SSYNC_DEVICE_APKS/debug/"
cp android/app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk "$SSYNC_DEVICE_APKS/androidTest/debug/"
if [[ ${SSYNC_DEVICE_ARCHIVE_RELEASE:-0} == 1 ]]; then
  mkdir -p "$SSYNC_DEVICE_APKS/release"
  cp android/app/build/outputs/apk/release/app-release-unsigned.apk "$SSYNC_DEVICE_APKS/release/"
fi
(cd "$run" && find apks -type f -name '*.apk' -exec shasum -a 256 {} + | LC_ALL=C sort) >"$run/apks.sha256"
cargo build --locked --release -p ssync-cli --bin ssync --example device_replacement --example device_pin_inventory --target-dir target >"$run/cli-build.log" 2>&1
# Read-only peer checkout: the controller copies the executable before first launch.
test -x "$SSYNC_SERVER_ROOT/target/release/ssync-server" || { echo 'Build ssync-server before running this test' >&2; exit 1; }
export SSYNC_DEVICE_APK_DIR="$run/apk" SSYNC_DEVICE_TOOLS="$run/tools"
mkdir -p "$SSYNC_DEVICE_APK_DIR/debug" "$SSYNC_DEVICE_APK_DIR/androidTest/debug" "$SSYNC_DEVICE_TOOLS" "$run/controller"
cp android/app/build/outputs/apk/debug/app-debug.apk "$SSYNC_DEVICE_APK_DIR/debug/"
cp android/app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk "$SSYNC_DEVICE_APK_DIR/androidTest/debug/"
cp target/release/ssync target/release/examples/{device_replacement,device_pin_inventory} "$SSYNC_DEVICE_TOOLS/"
cp scripts/device/*.py "$run/controller/"
if [[ -n "${SSYNC_DEVICE_CLIENT_SHA:-}" ]]; then git diff --quiet "$client_sha" --; fi
{
  printf 'client %s\nserver %s\nextensions %s\nuploads-only %s\n' "$client_sha" "${SSYNC_DEVICE_SERVER_SHA:-not-recorded}" "${SSYNC_DEVICE_EXTENSIONS:-0}" "${SSYNC_DEVICE_UPLOADS_ONLY:-0}"
  shasum -a 256 "$SSYNC_SERVER_ROOT/target/release/ssync-server"
  (cd "$run" && shasum -a 256 apk/debug/app-debug.apk apk/androidTest/debug/app-debug-androidTest.apk tools/* controller/*.py)
} > "$run/artifact-provenance.txt"
# Read the test key from the disposable *writer* vault, never from phone files or adb.
bindings=$(mktemp -d)
lib="$bindings/libssync_ffi.dylib"
{ echo '== cargo build host dylib'
  cargo build --locked --release -p ssync-ffi --lib --target-dir target
  cp target/release/libssync_ffi.dylib "$lib"
  # Apple ld can emit the host dylib with a 4-mod-8 symbol-string pool, which
  # dyld refuses to load; realign before signing (see scripts/fix-dylib-stroff.py).
  echo '== codesign remove'
  codesign --remove-signature "$lib" 2>/dev/null || true
  echo '== align stroff'
  python3 scripts/fix-dylib-stroff.py "$lib"
  echo '== codesign ad-hoc'
  codesign -f -s - "$lib"
  echo '== uniffi-bindgen'
  cargo run --locked -p ssync-ffi --features bindgen --bin uniffi-bindgen -- generate "$lib" --language python --no-format --out-dir "$bindings"
} >"$run/scan-binding.log" 2>&1
{
  shasum -a 256 Cargo.lock android/native/Cargo.lock docs/PROTOCOL.md android/gradle/wrapper/gradle-wrapper.properties \
    android/app/src/main/jniLibs/{arm64-v8a,x86_64}/libssync_android.so \
    android/app/src/main/java/uniffi/ssync_ffi/ssync_ffi.kt \
    target/release/{ssync,libssync_ffi.dylib,examples/device_replacement,examples/device_pin_inventory}
} >"$run/client-artifacts.sha256"
shasum -a 256 "$SSYNC_SERVER_ROOT/target/release/ssync-server" "${SSYNC_SCAN:-$run/controller/w4-scan.py}" >"$run/fixture-artifacts.sha256"
test "$(git rev-parse HEAD)" = "$SSYNC_DEVICE_CLIENT_SHA"
git status --porcelain --untracked-files=no >"$run/tracked-status-before-device.txt"
cmp "$run/tracked-status-at-start.txt" "$run/tracked-status-before-device.txt"
PYTHONPATH="$bindings" PYTHONFAULTHANDLER=1 python3 "$run/controller/run.py" "$run"
test -f "$run/controller-complete"
echo 'DEVICE TEST OK'
