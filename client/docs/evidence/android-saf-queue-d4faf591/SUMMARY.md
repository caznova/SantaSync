# Android SAF upload queue: scoped device evidence at `d4faf591`

**The `SSYNC_DEVICE_UPLOADS_ONLY=1` gate was NOT RUN and stays open.** What passed here is the gate's
instrumentation sequence with every W4 step left out. Nothing was substituted for the scanner.

## Original gate: not run

- Command: `SSYNC_DEVICE_UPLOADS_ONLY=1 SSYNC_DEVICE_REQUIRE_CLEAN=1 SSYNC_DEVICE_REQUIRE_ISOLATED=1 scripts/device-test.sh`,
  unmodified, from a clean checkout of `d4faf591f07f27dc20c25f557bf3f3216b31cfa9`.
- It built the native libraries, both APKs, the CLI tools and the host binding, then exited 1 at
  `scripts/device-test.sh:115`: the supplied `w4-scan.py` is not on this host
  (`original-wrapper-not-run.log`). `scripts/device/run.py` never started, so no device was touched by the wrapper.
- No scanner file was created, stubbed or pointed at through `SSYNC_SCAN`.

## Scoped run: what was executed

`scripts/device-saf-queue-scoped.py` (sha256 in `artifacts.sha256`) subclasses the controller's `Run` and
repeats `Run.phase3_uploads` with the W4 calls removed. It used the wrapper's own run-local APKs, tools and
controller copies.

| | |
|---|---|
| Client | `d4faf591f07f27dc20c25f557bf3f3216b31cfa9`, clean tree during build and run |
| App APK | `ab5c6aa13282602c27ed7a56d92b43f488c82535e3b602b4fb37a1a036dd0b4e` |
| Test APK | `2221e36804a80b065d96cbeb0a3e806fb82d74edbd9dcd459f5f9d61c98ff52c` |
| Peer | `ssync-server` built from sSync-server `3a94dfc` (clean, `--locked --release`), sha256 `aad26086743033891efc97137abd63b4d0f83810c011e5d4941ca9c6f516e955`; `docs/PROTOCOL.md` byte-identical in both repositories |
| Peer mode | strict only (no extension flags); fresh data directory and fresh 48-hex bearer token per run; phone traffic through the controller's loopback tap |
| Device | new private `ssync-api36` AVD, `system-images;android-36;default;arm64-v8a`, SDK 36, `emulator-5554`, private `ANDROID_AVD_HOME`, private ADB server on port 55931, emulator started and stopped by the controller |

### Named cases (one `am instrument` invocation each, in controller order)

| # | Case | Result |
|---|---|---|
| 01 | `DeviceTest#firstRunAndSync` | OK |
| gate | `SafQueueDeviceTest#utcPolicyEditsSurviveRecreation` | OK |
| 02 | `SafQueueDeviceTest#queueSafBehindUtcWindow` | OK |
| gate | `UploadAdmissionWorkerTest#serverCooldownFencesProductionOwnerAndWakeReplacement` | OK |
| 03 | `SafQueueDeviceTest#startSafBeforeProcessKill` | expected `Process crashed` after the controller's `kill -9` of the reported PID |
| 04 | `SafQueueDeviceTest#resumedSafHasExactBytesAndNoGrant` | OK |
| 05 | `SafQueueDeviceTest#queueSafForTimedWake` | OK |
| 06 | `TimedSafWakeDeviceTest#timedSafWakeDrainsWithoutActivity` | OK |
| 07 | `SafQueueDeviceTest#queueSafDuringNetworkTransition` | OK |
| 08 | `SafQueueDeviceTest#revokedSafGrantCanBeRelinked` | OK |
| 09 | `SafQueueDeviceTest#cancelStalledSafThenLock` | OK |
| 10 | `SafQueueDeviceTest#forgetLockedSaf` | OK |
| 11 | `ParityUiTest#storageSecurityAndChangePasswordScreens` | OK |
| gate | `UploadAdmissionWorkerTest#clearForgetReopenAndConcurrentWorkLeaveNoAdmissionFile` | OK |
| extra | `SafQueueDeviceTest#consecutiveWifiAndWindowEdits` | OK (30 rounds) |

All nine `SafQueueDeviceTest` methods ran. `consecutiveWifiAndWindowEdits` has no launcher anywhere at this
revision, including the real gate; it was run afterwards on a separate fresh installation (preceded by a
second `firstRunAndSync`, `gate-firstRunAndSync.txt`) so it could not alter the sequence above.

The test bodies' assertions are in `SafQueueDeviceTest.kt` at this commit and ran unmodified. The
instrumentation output is in `instrumentation/`.

### Controller assertions that held (same code paths as the gate)

- No authenticated request before the HTTP warning was approved.
- No blob PUT reached the wire while the job was queued behind the UTC window.
- Kill barrier (`saf-kill-barrier.json`): 4 distinct PUTs acknowledged with 201, a further PUT held unforwarded,
  job `Running` with 16,777,216 journaled bytes, then `kill -9` of the instrumentation's own PID.
- Cold-worker resume with no Activity start: `POST /v1/log` 201 observed; none of the 4 acknowledged blobs was
  PUT again (`saf-wire.json`: `repeated_after_kill` 0).
- Restored file: 50,331,785 bytes read back, SHA-256 equal to the pushed source (asserted in case 04).
- Persisted URI grants read from the platform grant table (`saf-grants.json`): 1 queued, 1 killed, 0 completed,
  0 timed-wake, 0 network-wake, 0 relinked, 1 locked, 0 forgotten.
- Network transition: no transfer-route request while blocked on cellular; job drained after Wi-Fi returned.
- Cancel of a stalled PUT: `Cancelled` 88 ms after the tap.
- App-UID logcat for the whole SAF phase: no raw session key (binary, hex, base64) and none of the five picked file names.
- Final wire totals (`wire-evidence.json`): blob PUT 21 attempts = 13 × 201 + 8 withheld by the tap; no 4xx/5xx
  on any route except the expected 404 for `GET /v1/storage/features` on a strict peer.

Case 06 reports `Time: 7,163.341` because the controller advances the AVD clock to WorkManager's due time;
the invocation took 5.2 s of wall time.

## Not run, not covered

- W4, all of it: scanner positive control; storage scans `saf-killed`, `saf-locked`, `saf-forgotten`,
  `admission-cleanup`; the MediaProvider store adjudication at those four checkpoints, including the
  retained-WAL reproof and the media-file-in-app-storage check that live in the same function.
- The Lock check `scan.require_locked_session` normally reads the `saf-locked` W4 pull. Here the same function
  ran against a pull of only the two files it reads (`no_backup/session-locked`, `shared_prefs/session.xml`).
  It passed, but it is not the gate's snapshot.
- Extension-enabled peer (`SSYNC_DEVICE_EXTENSIONS=1`), so no 429/`Retry-After` path.
- The baseline `scripts/device-test.sh` suite, reboot gates, Q1 and Q2.
- One run only. No repeat for flakiness.

## Sanitization and cleanup

- Committed logs are the instrumentation stdout. The two `sessionFingerprint` values (a one-way digest) were
  redacted; the run's tokens, passwords and session key occurred 0 times in them
  (`instrumentation/redactions.json`). No screenshot, logcat, app-data pull or hierarchy dump is committed.
- The 32-hex value in case 03 is the per-invocation kill-barrier marker, not a credential.
- After the run: emulator, private ADB server, peer and tap had exited; the ADB port was closed; the
  controller's temporary directory (vault source, CLI state, token file, server data) was gone; the private
  AVD directory was deleted. Raw run output stays in host scratch only.
