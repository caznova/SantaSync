# Q2 F2/F3/F4 scoped closeout

## Candidate and ancestry

- Review baseline: `4d5d5e3fd801cf993e0b998f8af048c776982ab2` (`0678596e` cumulative review plus review evidence).
- Exact formatting topic merged: `32afb7cd0a58e08e7fafdbc0f065d2888e677395` (`fa9e6ec9b0940d458b982ac34d867a857a75d536` formatting-only change plus red/green evidence).
- Exact Android F4 topic merged: `b74e9c36d649e53d03bd33f2acce8820d33175e6`, parent `4d5d5e3f`.
- Candidate: `a4e73a924ae1899eb01d5da28705b649258c46b8`, with the F4 topic merged after the formatting topic. Parents are the requested reviewed baseline and the exact topics; no other source topic was added.

## Scoped closeout counts

- F2: 12 Rust files format cleanly: 5 root-workspace files and 7 under `macos/`. The 12 runtime/source diffs are rustfmt-only (line wrapping and import/layout changes); reviewed against `4d5d5e3f`, with no behavior change.
- F3: historical manifest retained unchanged; added 2 checksum-context files (`SHA256SUMS.HISTORICAL.md`, `SHA256SUMS.current-source`) and the formatter/manifest red-green record. Current-source entries verify. The historical `recovery.rs` digest is verified at `6d810a6d`; current file digest differs due to the previously reviewed local type-alias lint fix. The historical manifest's expected current-tree mismatch is documented, not overwritten or presented as a current-source pass.
- F4: 2 test-only files changed: Android instrumentation assertions for wire/stored byte progress and an all-miss disposable fixture mode. No product/runtime implementation files changed for F4.

## Verification on the fresh merged candidate

- `cargo fmt --all --check`: passed in the root workspace and `macos/` workspace.
- Current writer source checksum manifest: all 3 entries passed.
- Historical writer checksum: verified the historical `recovery.rs` bytes from `6d810a6d` as `65658a5a28a418f4ff19210eaa6c43e77ee3c1807202ed9c3421936f2ebdd4db`; current tree is `433c26e07b111e4470c0c0ac30ccd9f1ab30043dbddddccb4f5916ca5b5fc922`. This is the expected historical/current distinction, not a silent manifest refresh.
- Regenerated Android native libraries and Kotlin bindings from the candidate; generated Kotlin is byte-identical to app input for both ABIs. APK native libraries match the corresponding clean native build (original bytes or standard NDK `--strip-unneeded`).
- Built fresh app and instrumentation APKs, installed them in a clean API 36 arm64 emulator, and verified installed package hashes against the exact APK hashes:
  - `io.acaz.ssync`: `debfaf2d49599232f6591d8dcd42a4c8d210c4018eacb5162b277c93b8b1c693`
  - `io.acaz.ssync.test`: `4dff20162572bd77f4b237b3f76abb8bb94815ee7054f1ec5226a80491c8afc6`
- Passed `PinFocusDeviceTest#switchingFoldersReprioritizesPartiallyDownloadedPins` and `PinProgressDeviceTest#zeroBudgetAndAllMissFramesDoNotCountAsStoredProgress`. The sanitized outputs record `wire/stored` progress and the all-miss `178/0` case. arm64 was executed; x86_64 was built and ABI-verified only, not executed.
- Fresh Mac host F4 build SHA-256 (`libssync_android.dylib`): `dd3ccbf0d9e8d40601863d29fdcf1a0e309495f2f06ffea85a3f6bd8f552f17a`.
- No fresh iOS build or test is claimed from this merge.

## Evidence handling and attribution

`android/` contains only sanitized instrumentation output, ABI verification, native/APK digests, and the Mac F4 digest. The F4 test/fixture overlay is attributed to the exact two-file patch `test-only.patch` from the `studio/android-f4-test` topic (SHA-256 `96943b387baf535721e6475f7480b34bf860bc75a07ff80ea6070b9dab6e2065`); the rebuilt merged-candidate artifacts and test outputs are the closeout evidence. No tokens, fixture handshake output, private fixture logs, or private fixture payloads are attached.

## Unresolved external gates (not run)

Q1 scale/chaos, A1 delta/compression savings, W4/S1 venue items, NAS, power-cut testing, physical iPhone, fresh iOS native build/device test, main integration, and deployment remain external gates. No NAS, physical iPhone, power test, main merge, or deployment was performed.
