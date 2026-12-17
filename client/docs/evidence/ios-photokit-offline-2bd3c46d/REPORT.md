# iOS PhotoKit cases: offline logic evidence

Base: `2bd3c46dd6c369ebaaa55abea45823e5ad064041`. Only the standalone test harness and evidence are changed. Xcode 27.2 (27B52), iPhone 17 Pro Simulator, iOS 26.5 (23F77).

| Original UI test | Simulator mock result (each of two runs) | Real result |
| --- | --- | --- |
| `testCleanupTrackedPhotos` | 6 passed: no journal, four non-authorized statuses in one test, exact-ID deletion, already absent IDs, failed refetch, failed transaction | Not run |
| `testPhotoPickerJPEGAndVideoUpload` | 3 passed: JPEG/video ordering and in-place versus delivered fallback (nil and thrown), captured cleanup error with no partial batch, neither representation available | Not run |

`prepare.py` validates SHA-256 of both source excerpts before generating a dependency-free XCTest package. The cleanup excerpt (`ios/SsyncIOSApp/SsyncIOS/AppContainer.swift:292-310`) runs unchanged against task-local authorization, library, journal and transaction stand-ins, with `seed: false` and no seeding code in the target. The selection loop (`ios/SsyncIOSApp/SsyncIOS/ImportSession.swift:240-251`) runs unchanged against fake picker items and a spy budget; the enqueue boundary is replaced by a synchronous test sink. Payloads are short opaque byte fixtures, not decodable JPEG/MP4 files. This does not verify the real authorization prompt, PhotoKit transactions or Recently Deleted, picker UI, file/descriptor ownership, transcoding, or actual enqueue/upload and preview. The DEBUG cleanup calls PhotoKit directly, and the import takes concrete `PhotosPickerItem` values. Running those original cases under the current constraints is not possible. To close the real gap, get separate approval for an isolated throwaway device with synthetic seeded media and system prompts; otherwise, a separately approved dependency-injection change could exercise the app call sites offline but still would not verify PhotoKit.

## Commands

From the repository root; use a new evidence directory/device for a rerun. The device ID below was saved from `simctl create`, never selected using `booted`.

```sh
E=/Users/aof/work/ssync-client-work/photokit-offline-2bd3c46d-tmxllbon9
mkdir "$E"
python3 ios/scripts/photokit-offline/prepare.py "$E/PhotoLogic" > "$E/prepare.log"
xcrun simctl list devices --json > "$E/devices-before.json"
xcrun simctl create 'sSync PhotoLogic tmxllbon9' com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro com.apple.CoreSimulator.SimRuntime.iOS-26-5 > "$E/device-id.txt"
DEVICE=$(cat "$E/device-id.txt")
xcrun simctl bootstatus "$DEVICE" -b > "$E/boot.log" 2>&1
(
  cd "$E/PhotoLogic" || exit
  for RUN in mock mock-repeat; do
    xcodebuild -scheme PhotoLogic-Package -destination "platform=iOS Simulator,id=$DEVICE" \
      -derivedDataPath "$E/DerivedData" -resultBundlePath "$E/$RUN.xcresult" \
      -parallel-testing-enabled NO -only-testing:PhotoLogicTests CODE_SIGNING_ALLOWED=NO test || exit
  done
)
for RUN in mock mock-repeat; do
  xcrun xcresulttool get test-results summary --path "$E/$RUN.xcresult" > "$E/$RUN-summary.json"
  xcrun xcresulttool get test-results tests --path "$E/$RUN.xcresult" > "$E/$RUN-tests.json"
done
xcrun simctl shutdown "$DEVICE"
xcrun simctl delete "$DEVICE"
xcrun simctl list devices --json > "$E/devices-after.json"
```

## Verification and cleanup

- `mock-verification.txt` is derived from the two actual xcresult bundles and the simulator cleanup log. Both runs passed the same nine test IDs without failures or skips. The initial scheme-name/path attempts did not run any tests; their logs and the first attempt's bundle are retained separately.
- Both passing bundles (`mock.xcresult`, `mock-repeat.xcresult`), per-case JSON, build logs and simulator inventories are retained under `$E` outside scratch. There is no real PhotoKit xcresult; no Photos/PhotosUI linkage in the test bundle (`test-binary-linkage.log`). No Photos library access, TCC change, shared GUI interaction, or listener was used.
- In-memory cleanup fixtures clear journal, asset and event state in `defer`; picker values are test-local. The owned simulator was shut down and deleted; its on-disk device directory was absent afterward. Before/after device IDs and states matched, including the pre-existing booted simulator. Evidence and build artifacts were retained.
