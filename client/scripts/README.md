# scripts

Build and check scripts.

## build-android-libs.sh

Builds `libssync_android.so` (ssync-ffi plus the Android playback adapter in `android/native`) for arm64-v8a and x86_64 into `android/app/src/main/jniLibs` (cargo-ndk, API 29),
then generates the Kotlin bindings from the arm64 artifact. Source the Android toolchain `env.sh` first.

The local store is SQLCipher with a vendored static OpenSSL (`CLIENT_API.md` §4), so the library still needs
only `libc.so`, `libdl.so` and `libm.so`. The script sets `LIBSQLITE3_FLAGS="-DSQLCIPHER_OMIT_LOG
-DSQLCIPHER_OMIT_LOG_DEVICE"`; without it SQLCipher logs to logcat and links `liblog.so`. Check with
`llvm-readelf -d <lib> | grep NEEDED`.

The host ABI contract exercises create/rewrap, conflict preflight, CRUD, streaming callbacks and
cancellation, as well as generated exception variants, versioned readers and the read-size cap.
It uses both the prepopulated and `--empty` modes of the real loopback fixture used by
`:app:bindingIntegrationTest`. On the development Mac, from the repository root:

```sh
export PATH="$HOME/.cargo/bin:$PATH" CARGO_BUILD_JOBS=6
cargo build --release --locked -p ssync-ffi --lib --example binding_fixture
out=$(mktemp -d)
cargo run --locked -p ssync-ffi --features bindgen --bin uniffi-bindgen -- \
  generate target/release/libssync_ffi.dylib --language python --no-format --out-dir "$out"
ln -s "$PWD/target/release/libssync_ffi.dylib" "$out/libssync_ffi.dylib"
SSYNC_FIXTURE="$PWD/target/release/examples/binding_fixture" PYTHONPATH="$out" \
  python3 crates/ssync-ffi/tests/binding_contract.py
```

The Swift C header check regenerates Swift bindings (with the crate `uniffi.toml`, then with
`ios/native/bindgen.toml`), rejects Swift keyword quoting in the header, compiles it as C11 with
`-Werror` and, when `swiftc` exists, typechecks the generated Swift:

```sh
crates/ssync-ffi/tests/swift_header_c.sh target/release/libssync_ffi.dylib
```

## device-test.sh

On the prepared Mac, source `~/work/sSync-client-work/env.sh`, then run `scripts/device-test.sh` from a checkout. Requires Python 3, ffmpeg (libx264), the rootable API 36 arm64 `ssync-api36` AVD, the real server checkout (`SSYNC_SERVER_ROOT`, default `/Users/acaz/projects/sSync-server`) and the bundled replacement `scripts/device/w4-scan.py` (`SSYNC_SCAN` overrides its path; the wrapper records the actual digest, not the historical external scanner pin). **Both sSync packages on the test AVD are uninstalled**, including their old data. Hardware and unrelated emulators are never installation targets.

Each invocation builds the native bindings, app, test APK and CLI. Build `target/release/ssync-server` in the server checkout beforehand; the controller copies that executable into its private run sandbox so a concurrent rebuild cannot change the test peer. It generates new secrets and imports an actual vault, serves reads through a loopback byte-counting tap, drives Compose and Media3 on the emulator, then removes the temporary server, CLI state and source files. The tap holds a real partial log response or a not-yet-served chunk at a deterministic kill point; no fake responses or app test hooks are involved. WorkManager runs the pin downloads. Offline checks stop the actual server. A booted test AVD is reused; an emulator started by the script is stopped on exit.

Output is private to the current user under `$SSYNC_DEVICE_OUT/run-*` (default `android/app/build/device-test`): build logs, per-phase instrumentation output/timings, secure-window screenshots, app-UID logcat and the interrupted-sync, explicitly locked and final app-data pulls. The locked pull is taken after Lock and force-stop but before password entry; it must contain the locked mark and no wrapped session. The controller separately checks internal/external MediaStore file rows and the AVD's ANR/tombstone files for fixture markers. All files and filenames of each pull, including WorkManager/prefs/cache and changed shared storage files, go through the unmodified scanner with the entire needle list. Shards use hard links to bound scan wall time. The sole expected non-vault magic is AndroidX's standard `no_backup/androidx.work.workdb` SQLite job DB; even it and its side files must contain zero forbidden strings. A layout check also validates the exact wrapped-session and device preference schemas; device instrumentation inspects every WorkSpec input, unique name and tag. After the host-password, reboot and interrupted-transfer phases the controller checks share revocation across Lock/reunlock, removes one newly pinned blob from the throwaway server, verifies other pins complete, and rotates the token through the app without losing those pins. The final phases also replace the installation repeatedly in one process, deliver a stale worker result, queued read and window error, inject a scheduling failure for the new queue, and inspect the live download notice in the Forget dialog. The storage checks also search inside allowed database files (including raw MediaProvider stores and journals) for binary fragments of the actual fixture media and writer thumbnails. A no-Activity phase imports a marker under an existing pin and forces the installed periodic sync job by its Android job ID; the dedicated AVD clock is advanced to WorkManager's due time and restored in `finally`. The marker must already be fully local before the test reads it. The cold scheduler failure phase stops the process and temporarily replaces only WorkManager's DB path with a nonempty directory. With the server stopped, it opens the Activity, opens a local photo and checks the unavailable pin/download controls, then restores the DB and its journals. Other phases keep a preview and a playing video visible across sync, pop a folder during a changed sync after a writer import, recreate an Activity across Lock, delay a blocking connection edit across Forget, post a notification between dialog approval and reset, and switch languages between Forget approval and notification cleanup. A successful run ends with `DEVICE TEST OK` and records `exit-status`.

For exact-pair evidence, set `SSYNC_DEVICE_REQUIRE_CLEAN=1` and `SSYNC_DEVICE_REQUIRE_ISOLATED=1`, point `ANDROID_AVD_HOME` at a private `ssync-api36` data directory, and set an unused nondefault `ANDROID_ADB_SERVER_PORT` (no `ADB_SERVER_SOCKET`). Set `SSYNC_SERVER_ROOT`, `SSYNC_FIXTURE_SERVER_REVISION` and `SSYNC_FIXTURE_SERVER_SHA256` to the pinned peer. Use separate `SSYNC_DEVICE_OUT` directories for strict (default) and `SSYNC_DEVICE_EXTENSIONS=1`. Extension seed imports use one CLI worker and a separately paced writer tap; the Android tap and the server's default limits are unchanged. The per-run evidence includes the isolated AVD identity, archived APKs and their run-relative digests, Gradle dependency graphs and checksum metadata, and route counts without credentials or request bodies. `SSYNC_DEVICE_ARCHIVE_RELEASE=1` also archives an unsigned release APK and release dependency graphs; instrumentation still uses the debug pair.

`scripts/device-saf-queue-scoped.py OUT_DIR` is for a host without `w4-scan.py` only. Run `scripts/device-test.sh` with `SSYNC_DEVICE_UPLOADS_ONLY=1` first and keep its failure; then point `SSYNC_DEVICE_APK_DIR`, `SSYNC_DEVICE_TOOLS` and `SSYNC_SCOPED_CONTROLLER` at that run's `apk`, `tools` and `controller` directories, put the generated Python binding on `PYTHONPATH`, and keep the isolated-mode variables. It repeats the upload-only instrumentation sequence and its wire, kill-barrier, grant and logcat checks, omits every W4 scan and the MediaProvider adjudication, and writes `scoped-outcome.json` naming what was not run. A pass is scoped evidence and never the gate.

Separate instrumented gates cover storage/password UI parity and the native upload queue (grouped batch, process death after acknowledgement, no upload bytes resent, read-back). The extension mode also fills the pinned upload slots, observes a real 429 and `Retry-After`, and retries the queued job after a controller-owned delay. These native API tests use synthetic sources and a separate fixture: they do not qualify shipping SAF recovery, automatic app backoff or focus behavior.
