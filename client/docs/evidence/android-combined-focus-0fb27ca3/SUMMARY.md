# Exact-Build Mixed-Export Integration Verification (`0fb27ca3`)

- Tested client SHA: `0fb27ca3e517759c5ed6d067e67d190d57299c43` (parents: `89af8b501e77cab5d4db21250eba293f85cc97b0`, `65f290acb33c8f70d20e77f349d481c91c955971`)
- Server SHA: `3a94dfc4aa0c54e0be999bd38166c49001e89783`
- Server binary sha256: `7645ed1d8ab5261d71dc0e6466ffe16154a1f2f6030a8476339e00f24fe52ba4`
- Toolchain env: `~/work/sSync-client-work/env.sh` (Temurin JDK `21.0.13.1+2-LTS`, Android NDK `28.2.13676358`, Gradle `9.6.0`, `cargo-ndk` clean build with zero stale cached JNI artifacts)
- Native libs (rebuilt from scratch for both ABIs):
  - `arm64-v8a/libssync_android.so`: `42481f6a5be3434428d97cd09c1f9d098549996331ebd69d3cd40f47451858c3`
  - `x86_64/libssync_android.so`: `c9b986fb342c9ad6ebc5fda43f7b6024f0719ee4345cd4a8ad4b06d086a9c513`
- Installed APKs (verified fresh hashes; `dfc146d4` stale APK hash `91dcec7d...` not carried forward):
  - `app-debug.apk`: `a30395d642689d8ef98d1acaf636c4d194cf5cea0b5d6e2936636c2e4882f226`
  - `app-debug-androidTest.apk`: `e4f7dc1bc5156ac729d318094d591d8b0a32effe7b307cb3136004e539a1f2e6`

## API 36 Mixed Test Result (Fresh Private Peer)

- Test: `io.acaz.ssync.MixedLoadDeviceTest#mixedLoadRetainsPerLaneProgressAcrossBrowserFocusSwitch`
- Result: **PASS** (`OK (1 test)`, `Time: 2.389s`)
- Checkpoint (`mixedLoadCheckpoint`):
  `focus=A->B accepted; upload=Running:0; export=Done:4194341 err=null; pinA=Partial; pinB=None; pinDownloaded=4194350`
- Final (`mixedLoadFinal`):
  `upload=Done:4194341; export=Done:4194341:4194341; pinA=Full; pinB=Full; thumbFocusedBytes=3718; thumbCachedBytes=3718`

## Regressions & Strict Lint

- `cargo test --locked -p ssync-core export`: PASS (20 unit passed, 1 ignored crash child; 17 integration passed in `tests/vault.rs`)
- `cargo clippy --locked -p ssync-core --all-targets -- -D warnings`: PASS (0 warnings)
- `./gradlew --no-daemon lintDebug`: PASS (`BUILD SUCCESSFUL`, 0 errors)

## Exact Scope & Limits (Independent Review)

- **Export fd path/durability (`crates/ssync-core/src/export.rs`, `export_queue/dest.rs`)**:
  Walk uses `O_PATH | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW` on Linux/Android so traverse-only ancestors (`0111`/`0771`/`0711`) succeed; every retained directory fd is immediately reopened in-place via `openat(dir, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC)` so `fsync`/`sync_all` and `Dir::read_from` never hit `EBADF`. Vault-root refusal and symlink bounds remain intact.
- **Four-lane overlap limits in `MixedLoadDeviceTest`**:
  - No `MainActivity`, Compose UI, `WorkManager`, `TransferManager`, or Android SAF `DocumentFile`/`DurableExportStore` is exercised.
  - **Upload lane**: driven directly via `reader.transferRunQueue` on a test 2-thread pool, held on the wire by `PinBlobGate`.
  - **Export lane**: driven directly via `reader.exportEnqueueFile` + `reader.exportRunQueue` into a raw POSIX path (`app.filesDir/mixed-load-export`, not SAF); note `mixed-load-export` is outside `temp` and not cleaned in `finally` (relies on `pm clear` between runs).
  - **Pin lane**: driven synchronously on the test coroutine via `reader.pin_download_step(1u)` before the `A -> B` focus switch, then drained after upload/export complete (does not overlap concurrently with the focus switch or thumbnail demand).
  - **Thumbnail/focus lane**: uses real `BrowserFocus` + `withFocusLease` + `runThumbnailDemand` + `FocusedThumbnailStore`, without Compose/NavHost UI; thumbnail bytes are asserted after `gate.resume()` and lane drain, and per-step focus-switch latency is not separately timed beyond the total instrumentation time (`2.389s`).
  - **Fixture bytes**: `fixtureBytes()` uses a deterministic byte formula rather than `shake_256(name)` as stated in its kdoc (size `4 MiB + 37` and `fixturePng256()` match `fixture.py:create_combined`).
