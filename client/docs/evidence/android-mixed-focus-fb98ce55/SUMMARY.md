# Android Mixed-Focus Device Evidence — `fb98ce55`

- **Client commit:** `fb98ce55cf4c15418b8e8adf80a367aff053a930` (`task/closeout-audit-tmxd2gwwp`)
- **Test executed:** `io.acaz.ssync.MixedFocusDeviceTest#acceptedFocusDispatchesNewFolderPinWhileOldFolderUploadIsHeld` (`numtests=1`, `OK (1 test)`, `Time: 1.453s`)
- **Environment:** Owned private API 36 AVD (`system-images;android-36;default;arm64-v8a`, `emulator-5554`), isolated private ADB server (`ANDROID_ADB_SERVER_PORT=55849`, private `ANDROID_AVD_HOME`), fresh disposable `binding_fixture --empty` peer bridged via `adb reverse`.
- **Toolchain:** OpenJDK `21.0.13.1+2-LTS` (Temurin), Gradle `9.6.0`, Android NDK `28.2.13676358`, `cargo-ndk 4.1.2`.
- **Verified behavior:**
  - `mixedFocusCheckpoint=focus=A->B accepted; upload A=Running; pin A=None; pin B=Full; pin wire bytes=8238`
  - Focus transitioned from folder `A` to `B` while upload `A` remained held at `PinBlobGate` (`TransferJobState.Running`).
  - `pin_download_step(1u)` dispatched and completed pin `B` (`LocalState.Full`, `8238` wire bytes) while pin `A` remained `LocalState.None`.
  - After releasing `PinBlobGate`, upload `A` completed (`flight.get(30, SECONDS) == 1u`, `TransferJobState.Done`) with no lost progress.
- **Limitations:**
  - Scoped to this single instrumentation test against a fresh disposable `binding_fixture --empty` loopback peer; does not cover `PinFocusDeviceTest`, `SafQueueDeviceTest`, W4, or `ssync-server` end-to-end.
  - Upload `A` is held at the test `PinBlobGate` HTTP proxy while `pin_download_step(1u)` is invoked directly after `BrowserFocus` accepts `A -> B`.
