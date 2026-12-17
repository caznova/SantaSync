# Android app

Debug and release use the same Rust reader as the desktop client. The app stores its index/settings under private `filesDir/vault` and its encrypted blobs under `noBackupFilesDir/vault-cache`. Android cannot purge those blobs as disposable app cache: pinned and unpinned chunks share this store and only the core knows which are safe to evict. The only supported ABIs are arm64-v8a and x86_64 (API 29+).

## Build from a fresh checkout

From the repository root on the prepared development Mac:

```sh
source /Users/acaz/work/sSync-client-work/env.sh
./scripts/build-android-libs.sh
cd android
./gradlew :app:assembleDebug :app:testDebugUnitTest :app:lintDebug
```

The app links [`native/`](native/README.md), a thin playback-version adapter, and this checkout's `ssync-ffi` into a single `libssync_android.so` (one core and one SQLCipher runtime). File version checks do not fetch content or depend on the size or timestamp shown to the user.

The script uses cargo-ndk and the installed Rust Android targets, builds **release** native libraries even for a debug APK, then uses the matching UniFFI CLI to generate Kotlin from the arm64 library. Rerun it after pulling Rust core, FFI or binding changes. `app/src/main/jniLibs/` and `app/src/main/java/uniffi/` are generated and ignored; neither belongs in git. Gradle supplies JNA from its Android AAR. The APK is `app/build/outputs/apk/debug/app-debug.apk`.

The platform cleartext opt-in is disabled in all variants. Vault traffic uses the native Rust transport, not Android's manifest policy: HTTPS is preferred; Join, Edit and Create still support explicitly confirmed HTTP for private tunnels/LAN and local DEV fixtures. The app cannot attest that an HTTP endpoint is on a private network; do not send real credentials over an untrusted cleartext link.

## Tests and demo

- `./gradlew :app:testDebugUnitTest` runs the fast app tests using an injected fake. The fake and demo media are **not** in the ordinary debug/release app.
  `RateLimitedWorkerTest` exercises the production pre-restore worker gate with a controlled clock, reopened owners and early wakes. Request-budget `rate_limited` is a distinct typed error (nullable millisecond hint), not `upload_busy` or a protocol/network failure. Workers persist a separate non-secret `rate-limit/not-before` deadline, honor at least the normal 30-second backoff, and recheck before session restore; Forget removes it. Existing in-flight requests are not recalled. `bindingIntegrationTest` covers generated error lifting/lowering and actual native/app `configure` refusals; wire responses missing or carrying invalid hints are rejected by the Rust contract tests, not repaired in Kotlin.
- The host Python ABI gate, `binding_contract.py`, builds and tests the generated UniFFI bindings. See [`scripts/README.md`](../scripts/README.md) for the commands.
- `./gradlew :app:bindingIntegrationTest` builds the Mac cdylib and a test-only Rust writer/loopback server, then uses desktop JNA in a JVM to drive the generated API and the real app factory. Install the pinned host toolchain with `rustup toolchain install 1.99.0`; the task invokes it explicitly because Rust 1.94 can produce a Mach-O string table rejected by newer macOS dyld. No emulator, account, external server or persistent test vault is required. Run the native build script first as for a normal build.
- From the repository root, `scripts/device-test.sh` builds both native ABIs, the ordinary debug APK and its test APK, then runs the real reader UI on the dedicated rootable `ssync-api36` AVD. **It uninstalls `io.acaz.ssync` and its test APK on that AVD.** See `scripts/README.md` for prerequisites and evidence. No vault plaintext is needed in screenshots: the activity uses `FLAG_SECURE`, including in Recents.
- For the settings UI gate, build `:app:assembleDebug :app:assembleDebugAndroidTest`, then run the commands below on the dedicated test AVD. `-g` grants `POST_NOTIFICATIONS` before the Activity launches; otherwise the permission dialog can cover the UI on a fresh API 33+ install.
- `./gradlew :app:assembleDemo` builds the explicitly fake app (`io.acaz.ssync.demo`), with a separate app-data sandbox. The demo accepts `http://demo`, test token `demo-token` and password `correct horse`.

Run from `android/`, with `ANDROID_SERIAL` set to the dedicated test emulator (not a personal device):

```sh
adb install -r -t -g app/build/outputs/apk/debug/app-debug.apk
adb install -r -t -g app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk
adb shell am instrument -w -r \
  -e class 'io.acaz.ssync.ParityUiTest#storageSecurityAndChangePasswordScreens' \
  io.acaz.ssync.test/androidx.test.runner.AndroidJUnitRunner
```

Require `OK (1 test)` in the output; `am instrument` can exit zero even when a test fails.

### SAF export receipt cuts

Run `scripts/device/export-r10.py --cuts-only` from the repository root with the debug app/test APKs, a fresh API 36 AVD named `ssync-r10-*`, and a fresh loopback fixture session. See `--help` for inputs and hash pins. This mode is separate from the original replay: the final pre-URI cut intentionally leaves an unresolved ownership reservation, which cannot certify cleanup for Forget.

The host kills only the instrumented app PID, checks that the provider stays up, and saves the before/after provider inventory, authenticated receipt checkpoints, grants, and app memory reports under `--out`. The test cuts after provider create but before URI return, and after readback verification but before the publication receipt commits. It uses the Transfers UI to retry twice and verifies document IDs and SHA-256 digests across collisions, revocation, relink, and restoration of the old grant.

## Transfer settings

See the [Phase 3 matrix](PHASE3_MATRIX.md) for shared API dependencies and integrated gates.

Storage's bandwidth picker sets the same upload and download cap in MiB/s; Unlimited sets both rates to zero. A saved pair no preset matches (for example different upload and download rates) selects no chip and is shown as a custom limit until a preset replaces it. The existing `setTransferLimits` binding caps remote blob traffic, not cache hits. Local exports also read the saved download rate when they start pacing each file. Android saves the two existing non-secret rate preferences together after the core accepts the change and reapplies them when a session unlocks (including a background-worker-only restore) or when the unlocked UI starts. The Compression and Delta transfers switches call the core's `set_writer_options`; the core stores them per vault in its encrypted store (never in Android preferences), so they survive Lock and are erased by Forget. Both default to on and are disabled until the unlocked core reports the saved values. Compression applies to uploads queued after the change; delta (same-file chunk reuse for overwrites of at least 8 MiB, which the server can observe) is decided when a queued group starts, and turning it off also discards the saved fingerprints. A refused change keeps the displayed value.

## Viewer memory limits

One full-image decode at a time. The versioned reader verifies at most 8 MiB of encoded data before any codec is invoked. The per-image ceiling is 64 MiB: 4 MiB fixed staging + 3 times encoded length (input, codec copy and metadata) + a format cost times the input pixel area rounded up to 32-by-32 tiles. Baseline 8-bit JPEG costs 16 bytes/pixel (pixels, orientation copy and working planes); progressive JPEG costs 32 including full-resolution DCT coefficients. Static PNG costs 24 (including 16-bit/interlaced intermediates); simple static VP8/VP8L WebP costs 32 including prediction/transform planes. Extended/animated WebP, GIF and HEIF have no admitted cost: canvas dimensions alone cannot bound frames, references or private codec allocations. Unrecognized profiles and ancillary PNG streams of unknown decoded size also use the thumbnail and Open with. ImageDecoder applies orientation and rejects incomplete input. Platform decoder-private memory is not measured by these estimates. Media3 keeps its sample index (~24 bytes per video frame or audio packet); playback range buffers do not bound that index.
