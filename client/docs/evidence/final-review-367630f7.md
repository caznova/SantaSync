# Scoped Final Client Review — `367630f7`

Independent scoped review performed in a fresh client worktree at exact `367630f7d1d461e00959728c685661af36c048e9` (`review/final-closeout-tmxd4mra7`). This is a review/evidence record, not a release or `main`-merge approval.

## 1. Audited Fixes (Prior Findings & Regressions Only)

- **Mixed-focus device test (`fb98ce55`, `android/app/src/androidTest/java/io/acaz/ssync/PinFocusDeviceTest.kt`):** `MixedFocusDeviceTest#acceptedFocusDispatchesNewFolderPinWhileOldFolderUploadIsHeld` isolates a held upload in folder `A` via `PinBlobGate` (`TransferJobState.Running`), transitions `BrowserFocus` `A -> B` through `withFocusLease` / `runThumbnailDemand`, invokes `reader.pin_download_step(1u)`, verifies pin `B` completes (`LocalState.Full`, `8238` wire bytes) while pin `A` remains `LocalState.None` and upload `A` stays `Running`, then releases `PinBlobGate` and verifies upload `A` completes (`1u`, `Done`). Shared `upload`/`source` helpers preserve `PinFocusDeviceTest` without regression.
- **Staged admission atomicity (`3ddadaa0`, `ad804318`, `StagedAdmission.kt`, `TransferManager.kt`):** Atomic `OPEN -> CLAIMED` CAS linearizes each enqueue against non-blocking `cancel()`; `release()` CAS preserves `CLOSED`; `admit` returning `false` or throwing increments `failed` (never `admitted`) and drops remaining entries so `resident == 0`. No regressions in `PendingOnlyStopTest` or `StagedAdmissionTest`.
- **Bounded provider walk (`41f7d713`, `b6789e5e`, `8e0dc7f9`, `51d139d5`, `SourceTreeWalk.kt`, `TransferManager.kt`, `UploadFlow.kt`, `SafWideFolderCursorCancelDeviceTest.kt`, `SyntheticDisposableSafProvider.java`):** Replaces `DocumentFile.listFiles` with `SourceTreeWalk` over one projected `DocumentsContract` child cursor per directory, fails closed on null/exception/malformed rows, deterministically closes cursors on exhaustion/error/abandon/completion, and isolates walk cursor counts via `ssync:resetCursorStats`.

## 2. Ledger vs. Actual Logs & Tested SHA

- **SHA ancestry:** All 23 commit SHAs cited in `docs/evidence/closeout-scope-51d139d5.md` and `docs/evidence/android-mixed-focus-fb98ce55/SUMMARY.md` resolve in `sSync-client` and are ancestors of `367630f7`.
- **Mixed-focus evidence (`367630f7` / tested at `fb98ce55`):** `SUMMARY.md` matches `instr-mixed-focus.log` verbatim (`OK (1 test)`, `Time: 1.453s`, `mixedFocusCheckpoint=focus=A->B accepted; upload A=Running; pin A=None; pin B=Full; pin wire bytes=8238`). `367630f7` adds only `docs/evidence/android-mixed-focus-fb98ce55/` (code-identical to `fb98ce55`). Regenerating `ssync_ffi.kt` at `367630f7` reproduced the exact SHA-256 recorded in `native-and-fixture.sha256` (`0c6ae40709572757948d78923887dd37848f716d760717514accf0e866b1da29`).
- **Ledger attachment & log gaps:**
  - `docs/evidence/closeout-scope-51d139d5.md` remains anchored at `51d139d5` (prior to `fb98ce55`/`367630f7`), so its Mixed Focus row predates `android-mixed-focus-fb98ce55/`.
  - `SafWideFolderCursorCancelDeviceTest` (`51d139d5`) has no committed raw `instr-*.log` or `apk.sha256` under `docs/evidence/` (its metrics appear only in the `51d139d5` commit message and ledger prose). Likewise `7f0f71fe`, `8a354a3b`, `7a371abb`, and `d4c80443` lack committed raw log directories.

## 3. Verification Executed at `367630f7`

- `cargo test --workspace --locked`: **984 passed, 0 failed, 33 ignored**
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: **0 warnings (exit 0)**
- `cargo clippy --manifest-path android/native/Cargo.toml --all-targets --locked -- -D warnings`: **0 warnings (exit 0)**
- `android/gradlew :app:testDebugUnitTest`: **282 passed (62 suites), 0 failed, 0 skipped**
- `android/gradlew :app:bindingIntegrationTest`: **16 passed (1 suite), 0 failed, 0 skipped**
- `android/gradlew :app:lintDebug`: **0 errors, 0 warnings** (82 informational findings)
- `android/gradlew :app:compileDebugAndroidTestKotlin`: **passed**
- `PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/device -p 'test_*.py' -v`: **76 passed, 0 failed**
- **API 36 device run:** Not rerun. No missing assertion was demonstrated in the audited fixes, and both `MixedFocusDeviceTest` (`fb98ce55`) and `SafWideFolderCursorCancelDeviceTest` (`51d139d5`) have earlier device coverage (see the recovery ledger below for revision limits).

## 4. Preserved Scope Distinctions

- **No global cross-subsystem ordering inferred:** `MixedFocusDeviceTest` drives `BrowserFocus` + `runThumbnailDemand` + `SsyncVault` FFI directly against `binding_fixture --empty` and invokes `pin_download_step(1u)` explicitly. It does not prove global ordering across upload/export/pin/thumbnail workers, `MainActivity`/Compose/`TransferManager` orchestration, or `ssync-server`.
- **No real SAF provider paging or memory bound inferred:** `SafWideFolderCursorCancelDeviceTest` exercises app-side bounded pull (`512`), resident window (`<=256`), and walk cursor release (`1/1`) against `SyntheticDisposableSafProvider`. It does not prove provider-side paging, bounded provider memory, arbitrary real SAF provider behavior, or `SafQueueDeviceTest` end-to-end qualification.
- **No Apple transfer inferred:** Apple entries remain historical only; no Apple retest at `367630f7`.

## 5. Remaining Findings & Hard Prerequisites

- **MUST (audited scope): 0**
- **SHOULD (audited scope): 2**
  1. `android/app/src/main/java/io/acaz/ssync/UploadFlow.kt` (`rememberUploadFlow`, lines 58–62): if the composition scope cancels after `planUploadTree` returns an `UploadPlan` (with an open `SourceTreeWalk` tail) inside `withContext(Dispatchers.IO)` and before resuming on Main, `withContext` discards the returned `UploadPlan` without calling `abandon()`, leaking the open provider cursor.
  2. Commit the raw instrumentation log and `apk.sha256` for `SafWideFolderCursorCancelDeviceTest` (`51d139d5`) (and any other relied-on device runs missing committed raw logs) under `docs/evidence/`.
- **Hard Prerequisites (blocking release / `main`):**
  1. **Original W4 scanner gate (BLOCKED):** Fresh official cold strict + extension-enabled pair with the original raw W4 scanner (`scripts/device-test.sh`). Neither the `21d2b2c5` bounded MediaProvider filename disposition nor offline `POSTLOCK-ATTRIBUTION.md` replay alters raw W4 exits or completes the official pair.
  2. **Unchanged S1 server gate (OPEN):** Server S1 gate remains unchanged and must pass independently.
  3. **Durable SAF upload queue gate (`SafQueueDeviceTest`, `SSYNC_DEVICE_UPLOADS_ONLY=1`):** Still open; no passing run with recorded SHA.
  4. **Full Android mixed-load / multi-window qualification & `scripts/device-test.sh`:** Still open.
  5. **Apple retest/acceptance** at the current Core/FFI/server build (historical acceptance does not transfer).
  6. **Q1 scale/chaos, A1 delta/compression wire-savings gate, and Q2 release sign-off.**

Subsequent artifact recovery: see [device record provenance](device-record-recovery/README.md). The attachment gaps above describe the review snapshot, not the current ledger.
