# sSync iOS

Swift UI + Rust core integration for iOS.

```
ios/
├── build/                    # Rust xcframework (generated Swift is under SsyncBindings/Generated)
├── scripts/
│   ├── build-ios-libs.sh     # Cargo -> SsyncIOSFFI.xcframework + UniFFI Swift bindings
│   ├── generate-xcodeproj.py # Regenerates SsyncIOSApp/SsyncIOS.xcodeproj (deterministic)
│   └── sim-test.sh           # Loopback binding_fixture + xcodebuild test on iPhone 17 Pro
├── SsyncIOSApp/              # SwiftUI app + hosted test bundles
│   ├── SsyncIOS/             # App target (screens, container, demo mode, Info.plist, Resources)
│   ├── SsyncIOSIntegrationTests/  # XCTest hosted by the app, live Rust FFI + container audit
│   ├── SsyncIOSUITests/           # XCUITest for the SwiftUI screens (demo mode)
│   └── SsyncIOS.xcodeproj/   # Generated — do not edit by hand
└── SsyncIOSKit/              # SwiftPM package: SsyncBindings + SsyncIOSCore
```

## Architecture

- `SsyncBindings` (SwiftPM): raw FFI over the static Rust `SsyncIOSFFI` library.
- `SsyncIOSCore` (SwiftPM): `VaultClient` abstraction, its `RealVaultClient` implementation
  (Rust `SsyncCore` via FFI, SQLCipher `store.db`), and shared view models.
- `SsyncIOSFake` is a test target dependency, not a library product. Debug and Release
  package tests can use the RAM-only `FakeVaultClient`. The app compiles the same source
  for Debug UI tests and excludes it from Release builds.
- `SsyncIOS` app: SwiftUI screens (Setup/Locked/Files/Search/Pins/Settings, Media Lightbox,
  Transfers sheet) composed in `AppContainer`. Demo mode (`-uiTestDemo`) drives XCUITests.

## Security

- FFI passes protobuf-encoded bytes; SQLite (`store.db`, WAL) is SQLCipher-encrypted and
  excluded from backup (`VaultStoragePaths` sets `isExcludedFromBackup` on `vault` and
  `vault-cache`).
- `InMemoryMediaLoader` previews do not stage plaintext on disk. The Share Sheet and queued file
  exports do stage plaintext in `tmp/ssync-share-staging/` and `tmp/ssync-export-staging/`,
  respectively. Both use `.complete` file protection, backup exclusion and persistent ownership
  manifests. Lock revokes the session immediately and starts native close and staging cleanup
  asynchronously; outstanding cleanup receipts are retried when protected data becomes available.
- The container audit (`ZeroPlaintextContainerAuditTests`) scans every byte of every file in the
  app container for plaintext filenames, bodies, password, recovery key, or bearer token.
  Simulator can check file-protection attributes and backup exclusions, but cannot establish
  hardware Data Protection enforcement. Verify locked-device key unavailability, protected
  file access and biometric/Keychain behavior separately on a physical device.

### Physical-device Data Protection gate (not covered by Simulator)

Run this only on a provisioned, physical iPhone; do not count Simulator results as substitutes.
Use two separate products from the reviewed SHA: a Release-configured **hosted audit build**
with `ENABLE_TESTABILITY=YES`, and the **shipping Release build** with testability disabled
for manual checks. The integration tests use `@testable import SsyncIOS`; the checked-in Release
configuration does not enable testability. The override is for the audit only, not a change to
the shipping configuration, and does not enable `DEBUG` or demo mode.

The hosted `testProtectionClassesOfLiveArtifacts` check in `ZeroPlaintextContainerAuditTests`
is expected to skip on Simulator and to assert `.complete` for every observed live artifact
on device. Run it together with the real-vault
container audit so it observes the parent, vault/cache roots, SQLCipher store and any WAL/SHM,
cache blobs, and a staged Share Sheet export in `tmp/ssync-share-staging`. The audit's `.staged`
artifact is created with `TransientShareExporter.stage`; it does not explicitly observe queued
file-export staging in `tmp/ssync-export-staging` or include it in the protection-class counts.
Preserve the XCTest attachment with per-artifact `visited`/`complete` counts and the test result;
an absent WAL or SHM is not itself a failure.

Also perform and record these hardware-only checks using the separately installed shipping
Release product, without the XCTest runner or debugger attached. Use only disposable test data.
Test with the device locked (before first unlock after reboot, where supported):

1. Confirm the remembered session key cannot unlock while protected data is unavailable;
   after device unlock/protected-data availability, confirm ordinary recovery/cleanup can retry.
2. Exercise lock/background transitions and verify the privacy shield is immediate and no
   decrypted view or staged export is readable after the lock transition.
3. Exercise the configured biometric/passcode Keychain path, including denied/cancelled
   authentication and successful re-authentication; denial must never open the vault.
4. Separately re-run the hosted artifact protection-class audit with the audit build (it creates
   its own live store/cache and Share Sheet staging data). Retain device model/iOS version, build
   SHA, test outcome and redacted evidence; this is not an audit of the shipping app's container.
   The audit's counts do not cover queued file-export staging; verify that staging area separately
   if its protection classes need device-level confirmation.

An unsigned `iphoneos` build, Simulator test, or inspection of protection-class metadata alone
does not satisfy these checks. The host currently reports one available physical iPhone 17 Pro
Max on iOS 27.2.1 (network-connected); this establishes availability only, not that the device
gate was run or passed.

#### Build and run the hosted Release audit separately

From the repository root, generate the native libraries with `./ios/scripts/build-ios-libs.sh`
(full mode, including the device slice). Use separate, fresh DerivedData directories to avoid
mixing testable and shipping products. These unsigned commands validate compilation/linking
only; they neither install nor run tests:

```sh
GATE_DIR=$(mktemp -d /tmp/ssync-physical-gate.XXXXXX)
xcodebuild build-for-testing \
  -project ios/SsyncIOSApp/SsyncIOS.xcodeproj -scheme SsyncIOS \
  -configuration Release -sdk iphoneos -destination 'generic/platform=iOS' \
  -derivedDataPath "$GATE_DIR/audit-unsigned" \
  -only-testing:SsyncIOSIntegrationTests/ZeroPlaintextContainerAuditTests \
  ENABLE_TESTABILITY=YES CODE_SIGNING_ALLOWED=NO

xcodebuild build \
  -project ios/SsyncIOSApp/SsyncIOS.xcodeproj -scheme SsyncIOS \
  -configuration Release -sdk iphoneos -destination 'generic/platform=iOS' \
  -derivedDataPath "$GATE_DIR/shipping-unsigned" \
  ENABLE_TESTABILITY=NO CODE_SIGNING_ALLOWED=NO
```

Build-only validation of this procedure on Xcode 27.2 (27B52), using native inputs from
`c014576a38abe54b29952471e7cba981701ad0d6`: full native generation and both unsigned commands
above succeeded. Compiler logs confirmed `-O`/whole-module optimization in both app builds,
`-enable-testing` only in the audit app, and no `DEBUG` define; Release excludes `FakeVaultClient.swift`.
This validates the hosted test build, not test execution, signing, phone connectivity or hardware
protection. No signed-device audit or manual locked-device check was executed in this validation;
the physical gate remains open pending operator-provisioned signing, fixture routing and execution.

For actual device execution, configure approved development signing/profiles for the app and
hosted test bundle, pair/trust the phone, enable Developer Mode, and set `DEVICE_UDID` and
`TEAM_ID` locally. Use a dedicated test installation (the audit scans the whole app container;
do not mix it with personal/production vaults). Prepare the dedicated fixture below and export
`TEST_RUNNER_SSYNC_AUDIT_URL` and `TEST_RUNNER_SSYNC_AUDIT_TOKEN` securely before running:

```sh
xcodebuild test \
  -project ios/SsyncIOSApp/SsyncIOS.xcodeproj -scheme SsyncIOS \
  -configuration Release -sdk iphoneos -destination "platform=iOS,id=$DEVICE_UDID" \
  -derivedDataPath "$GATE_DIR/audit-device" \
  -resultBundlePath "$GATE_DIR/audit-device.xcresult" \
  -only-testing:SsyncIOSIntegrationTests/ZeroPlaintextContainerAuditTests \
  -parallel-testing-enabled NO \
  ENABLE_TESTABILITY=YES DEVELOPMENT_TEAM="$TEAM_ID"
```

Select the entire audit class so both checks share the same live-artifact observations; do not
run the Debug/demo UI suite as a Release gate. Restart the empty fixture before every new test
invocation. Require both audit tests to pass on device (no skips) and retain the attachment.
Then install a separately signed shipping Release product from fresh DerivedData, built with
`ENABLE_TESTABILITY=NO`, no test environment or demo launch arguments, and the reviewed shipping
signing/entitlements. Run the manual checks above on that product. Record both products' settings,
SHA and signing/entitlement differences; an audit build is not a shipping artifact.

#### Dedicated fixture reachable from the phone

`binding_fixture --empty` binds an ephemeral port on the **Mac's** `127.0.0.1`. The phone's
`127.0.0.1` is the phone itself; USB pairing or a network-connected Xcode destination does not
forward the fixture. Do not substitute the Mac's LAN IP without an explicitly configured relay.
Use either a dedicated, fresh empty test server reachable by the phone over authenticated HTTPS,
or, after operator approval, the following forwarding arrangement:

1. Build the host fixture with `cargo build --offline --locked -p ssync-ffi --example binding_fixture`.
   Launch a separate `target/debug/examples/binding_fixture --empty` process (respect
   `CARGO_TARGET_DIR` if set). Keep its stdin open without sending a newline for the whole run;
   EOF/newline shuts it down. Capture its two-line URL/token handshake in a private temporary
   file (`umask 077`), not the terminal, a shared log or a tracked file.
2. On that Mac, configure an approved HTTPS reverse proxy from a dedicated test hostname/port
   to the handshake's `http://127.0.0.1:<ephemeral-port>`. Forward the entire path (including
   `/v1`), methods, bodies and Authorization header unchanged. Use a valid hostname certificate
   and chain trusted by the app's native TLS client; Safari trust alone is not proof of native
   trust. Never disable certificate validation, add broad ATS exceptions, or change the fixture
   to bind all interfaces.
3. Restrict the proxy listener/firewall to the test phone on a private test network or approved
   VPN; provide phone-side DNS/routing to that listener. No public ingress, router port-forward,
   or public tunnel: the fixture uses a fixed, test-only bearer, not a deployment credential.
   TLS protects transport but does not make that known bearer safe for public exposure. Disable
   proxy request/header/body logging and use only synthetic vault contents. An encrypted,
   access-controlled VPN relay is also acceptable under the same isolation requirements.
4. Set `TEST_RUNNER_SSYNC_AUDIT_URL` to the phone-reachable HTTPS base URL (no credentials/query)
   and `TEST_RUNNER_SSYNC_AUDIT_TOKEN` to the captured token via the local runner environment.
   Do not put values in shell command arguments/history, scheme files, `.xctestrun` files or
   version control. Keep shell tracing off. This endpoint must not alias the read/mutation
   fixtures or a real vault; different URL spelling alone does not make a server dedicated.
5. Before the audit, verify phone-side routing/DNS/TLS and, if applicable, Local Network permission.
   A credential-free request from the phone can check reachability (an expected authentication
   rejection is not a vault-test pass); the native hosted audit must then confirm actual access.
   Host-only `curl` success is insufficient. If routing, TLS trust, signing or device access is
   unavailable, record a blocker rather than weakening security or claiming a pass.
6. Afterward stop only the fixture/proxy processes owned by this run, remove the temporary
   listener/firewall rule and private handshake, and unset the runner variables. Treat raw
   `.xcresult` bundles and build/test logs as sensitive until reviewed/redacted; publish only
   sanitized evidence, never tokens, recovery keys or vault contents.

## Build

```sh
./ios/scripts/build-ios-libs.sh           # Rust -> xcframework + generated bindings
python3 ios/scripts/generate-xcodeproj.py # regenerate the Xcode project after adding files
```

## Test

```sh
export PATH="$HOME/.cargo/bin:/usr/sbin:$PATH"
unset SDKROOT                              # host Cargo/Swift must not inherit an iPhone SDK
cargo build --offline --locked -p ssync-ffi --example binding_fixture
SSYNC_BINDING_FIXTURE="$PWD/target/debug/examples/binding_fixture" \
  swift test --package-path ios/SsyncIOSKit # core unit + macOS live FFI tests
./ios/scripts/sim-test.sh                   # full gate: native + unsigned device + Simulator tests
```

If `CARGO_TARGET_DIR` is set, use `$CARGO_TARGET_DIR/debug/examples/binding_fixture`
instead. The two bindings smoke tests share fixture startup: an explicit
`SSYNC_BINDING_FIXTURE` must be executable or the test fails; otherwise they try the
`CARGO_TARGET_DIR` product, then `cargo run --locked -p ssync-ffi --example binding_fixture`
with the appropriate `--empty` or `--managed` flag. Missing configuration never silently
passes a smoke test. A fixture launch/handshake failure fails the test.

The transfer schedule (Settings › Transfer Schedule (UTC), CLIENT_API §7.3) stores its daily UTC
windows in the owned preference domain (`transferPolicyWindows`, `"start-end,…"` in minutes).
The whole value is validated on every read and by the launch audit (`purgeUnexpectedKeys`).
A malformed, wrong-type or oversized value **fails closed**: it is never read as "no windows = all
day". `transferScheduleNeedsRepair` is then true, `transferPolicy` is applied as an explicit pause
(Core refuses every transfer), the audit replaces the untrusted bytes with an undecodable marker so
the state survives relaunch, and Settings shows a notice with **Clear Schedule (Allow All Day)**;
only a valid replacement or that explicit clear leaves the state. Invalid or >32-window assignments
are not stored. `VaultViewModel` re-applies the saved policy after every unlock and re-reads Core's
block at the next UTC window boundary while a session is open. Every such read is fenced by a policy
revision and the session lease, so a read that overlaps an edit, a connectivity change or a lock
cannot publish, notify the queue or own the timer. The boundary wait is stepped against the wall
clock, and the schedule is reconciled when the scene becomes active and on
`NSSystemClockDidChange` / `significantTimeChange`. An open boundary decision always wakes the
queue, and a row that Core refused while admission was opening is re-queued (bounded) instead of
parked. All of this is foreground only: there is no OS execution guarantee and no `BGTaskScheduler`
request, which the Settings note states. A wall clock before the Unix epoch has no UTC minute and
blocks scheduled work, as in Core. `TransferScheduleTests` cover parsing, the codec, the fail-closed
repair state and re-application; `TransferScheduleRaceTests` the held-read fences and the wake path
with an injected clock and sleeper; `TransferScheduleRealCoreTests` live-Core parity and the corrupt
schedule after relaunch + unlock; and the three `testSchedule…` XCUITests cover editing, validation,
accessibility labels, Thai text, the corrupt-storage notice and relaunches. Those relaunches pass
`-uiTestKeepPreferences`, which skips the demo mode's preference-domain reset so the test observes
what the previous launch stored; every other demo launch still starts clean.
`-uiTestCorruptSchedule` (DEBUG demo mode only) stores a damaged schedule before the launch audit.

Run only one Simulator gate at a time on a given UDID, including across worktrees.
A successful shortcut run is not evidence of a full release-gate pass.

By default `sim-test.sh` invokes fresh, locked native and host fixture builds (Cargo can
reuse its incremental cache). `--allow-cached-native` opts into reuse: the script checks the
native input fingerprint, build mode, platform slices, SQLCipher flags and output SHA-256
hashes against `ios/build/SsyncIOSFFI.provenance.json`, and checks the host fixture's build
inputs and timestamps. Missing or unverifiable artifacts are rebuilt. Keep the manifest,
xcframework and generated Swift bindings together. `--sim-only` builds for host and Simulator
and skips the unsigned device build; it is a development shortcut, not a device release gate.

Boot one test-owned Simulator named `iPhone 17 Pro` (or set `SSYNC_SIM_NAME`); use
`--device-id UDID` to select a particular existing Simulator. Open Files and initialize its
local **On My iPhone** provider first. Install `ffmpeg` on the host: the gate uses it to generate its
photo and video, and emits the one-page PDF fixture itself (no `cupsfilter`, which macOS 27 no
longer ships). The script clears an inherited `SDKROOT` so package products link against the SDK
xcodebuild selects. The script cleans up its private Files folder
and grants Photos permission only to the DEBUG test runner, which seeds synthetic test assets via
PhotoKit, records their exact `PHAsset.localIdentifier`s, and deletes only those tracked IDs in
teardown and interrupt recovery (leaving unrelated library assets untouched; iOS Photos itself
retains deleted items in its OS-managed Recently Deleted album, as PhotoKit provides no public API
to expunge it).

Photos imports attempt an in-place representation first and fall back to a system-delivered
representation when Photos cannot supply an openable in-place descriptor; the app opens the file by
duplicated POSIX descriptor and unlinks non-original temporary copies on every exit path without
ever deleting originals.

The script starts five independent loopback fixtures and a held-reply relay, builds `SsyncIOS`
for `iphoneos` without signing, then runs both test bundles serially on the existing `iPhone 17 Pro` Simulator
(no parallel test-device clones). Pass credentials and endpoints to hosted tests through the
test runner environment, not command-line arguments:

| Fixture | Variables passed to `xcodebuild` |
| --- | --- |
| Prepopulated vault (join/read) | `TEST_RUNNER_SSYNC_FIXTURE_URL`, `TEST_RUNNER_SSYNC_FIXTURE_TOKEN`, `TEST_RUNNER_SSYNC_FIXTURE_PASSWORD` |
| Empty vault (create/mutate) | `TEST_RUNNER_SSYNC_EMPTY_URL`, `TEST_RUNNER_SSYNC_EMPTY_TOKEN` |
| Dedicated fresh vault (container audit) | `TEST_RUNNER_SSYNC_AUDIT_URL`, `TEST_RUNNER_SSYNC_AUDIT_TOKEN` |
| Held durable reply | `TEST_RUNNER_SSYNC_DURABLE_PEER`, `TEST_RUNNER_SSYNC_DURABLE_TOKEN` |
| Queued durable receipt | `TEST_RUNNER_SSYNC_QUEUE_URL`, `TEST_RUNNER_SSYNC_QUEUE_TOKEN` |

Do not share fresh fixtures: these tests initialize their own vaults. Real-server `upload_busy`
qualification is separate; see `scripts/uploadbusy-wire.md`. Simulator runs do not qualify
physical-device Data Protection.

The preserved request-limit control config uses 100 requests/s with burst 100 both per credential
and globally. Recorded defaults are 20/s with burst 40 per credential and 200/s with burst 400
globally: the control raises only the per-credential bucket and lowers the global bucket. Its
successful prepopulated run is a single-principal control with a larger effective budget, not a
blanket increase and not evidence of a default-limits pass.

For a repeatable picker investigation, retain the full gate transcript and result bundle before
running any filtered test. Set `SSYNC_RESULT_BUNDLE_PATH` to a unique, unused absolute `.xcresult`
path outside `ios/build/SimulatorTests` (the reused DerivedData directory); the gate rejects an
existing path. If failure cleanup runs, its filtered Photos-cleanup test gets a separate
`-photo-cleanup.xcresult` sibling. Capture stdout/stderr and the script exit code in the same
run directory. Never re-use a bundle path: Xcode may prune prior results when DerivedData is
re-used. Run red/green comparisons on the same explicitly selected simulator UDID, first after a
simulator shutdown/boot (cold) and then without resetting it (warm); initialize the Files app's
On My iPhone provider before either run. The gate creates and removes its uniquely named provider
folder and synthetic contents, grants Photos permission to the test app, and seeds only its two
synthetic assets with exact-ID cleanup. A failed run may leave the Photos cleanup result as a
separate artifact. Do not reset the device between the full run and its result-bundle extraction.

The export test attaches the Files picker accessibility hierarchy at navigation trouble points
and on a missing seeded folder. Preserve these attachments with the unique XCResult; they
separate an absent provider/folder from an incorrect picker navigation transition. Run the
unfiltered `sim-test.sh` again after any narrow test fix: only that run plus both post-suite byte
comparisons (`notes.txt` and `งบประมาณ.xlsx`) qualifies the Simulator gate. Keep the original
red transcript immutable and separate from focused diagnostic and green runs; do not weaken
XCTest or shell-test timeouts to turn a red result green.

`openPickerFolder` permits one explicit 5-second presentation wait (the original budget),
then at most four navigation actions, with a final destination check after the last Back.
It adds no sleeps or per-transition waits. XCTest's normal query/tap synchronization is
not a wall-clock 5-second promise. A wall deadline spanning navigation could fail just
after a successful Back, before checking the resulting folder.
`testExportIntoNestedPickerFolder` exports into `Conflicts`, reopens the export picker,
asserts its retained nested location, and attaches that hierarchy. Use this test to seed
controlled export cold/warm runs; the conflict-upload test seeds a different (import)
picker and does not establish the export precondition. Retain reboot receipts and inspect
the next export's initial hierarchy as well; do not infer retention solely from run order.

The gate disables only Xcode's verbose system diagnostic collector
(`-collect-test-diagnostics never`): on affected hosts its post-suite `simctl diagnose`
can hang even beyond `--timeout=600`. XCTest attachments and the result bundle remain
enabled. Body summaries are not a pass: require the real `xcodebuild` exit, a readable
finalized xcresult, and both byte comparisons. Simulator commands have a 120-second
host bound; build/test commands have a 1200-second bound, and Photos recovery retains
its 75-second bound. `bounded-command.py` returns nonzero on timeout/interruption and
terminates only its newly created command process group, never shared simulator services.
These host bounds do not change XCTest wait budgets or assertions. Run its host-only
regressions with `python3 ios/scripts/test-bounded-command.py`.

## Release marker gate (arm64 device Release, 12 markers `strings`/`nm` at `0/0`)

`docs/PHASE3_PLAN.md` (P3-I1, P3-Q1) requires an arm64 device Release build with 12 markers at
`0/0` in `strings` and `nm`. `ios/scripts/release-marker-gate.py` is the checked-in definition.
The markers are DEBUG-only test/demo identifiers; finding one would mean that the RAM fake,
PhotoKit seeding/deletion, the demo password or a test launch switch shipped:

| Kind (tool) | Markers |
| --- | --- |
| Launch switch literal (`strings`) | `-uiTestMaintenance`, `-uiTestPendingErase`, `-uiTestPrivacyShield`, `-uiTestSearchQuery`, `-uiTestSeedPhotos`, `-uiTestCleanupPhotos` |
| Demo/test literal (`strings`) | `io.acaz.ssync.uiTestDemo`, `ssync-demo-pass-1234`, `debug.firstSyncCheckpointTrust` |
| Swift type (`nm`) | `FakeVaultClient`, `PhotoKitTest`, `VaultScreenDemoState` |

Optimized Swift stores string literals of at most 15 UTF-8 bytes inline as immediates, so
`strings` cannot see `-uiTestDemo` or `-uiTestReadOnly` even when they ship; a `0/0` for such a
literal proves nothing. Every literal marker is therefore longer than 15 bytes, and the
`-uiTestDemo`/`-uiTestReadOnly`/`-demoState` paths are covered by the suite name and the
`VaultScreenDemoState` type that they compile with. `--build` builds two products from the same
tree into fresh DerivedData: the shipping Release (`ENABLE_TESTABILITY=NO`, unsigned) must show
`0/0` for all 12, and a detection control (the same optimized Release with `DEBUG` defined and no
excluded sources) must show every marker through its tool. Each scan also requires exactly
arm64, an iOS device `LC_BUILD_VERSION`, non-empty scanner output and shipping anchors; any
scanner error fails the gate. Every Mach-O in the bundle is scanned, including fat containers
(`FAT_MAGIC` and `FAT_MAGIC_64`, either byte order, e.g. from `lipo -create -fat64`): they must
hold exactly arm64 and are checked and scanned through the slice extracted with `lipo -thin
arm64`, because `vtool` rejects fat64 files. The scripts run on Xcode's `/usr/bin/python3`
(3.9) as well as newer interpreters.

```sh
unset SDKROOT
./ios/scripts/build-ios-libs.sh                       # full mode (device slice)
python3 ios/scripts/generate-xcodeproj.py
python3 ios/scripts/release-marker-gate.py --build --work-dir "$(mktemp -d)/m" --report markers.json
python3 ios/scripts/test-release-marker-gate.py       # host-only regressions (stubbed tools)
```

`--app PATH` scans an existing `Release-iphoneos/SsyncIOS.app`. This is a build-artifact
check: it neither signs, installs nor runs the app and is not physical-device evidence.
Only `--build` qualifies the gate: its report says `"result": "PASS"`, `"qualification":
"paired"`, `"qualified": true`. A passing standalone `--app` scan (shipping or `--expect
present`) reports `"result": "ARTIFACT_SCAN_PASS"`, `"qualification": "artifact-only"`,
`"qualified": false` and prints `ARTIFACT SCAN PASS`, because it does not show that a control
built from the same tree exposes every marker. Consumers must require `qualified: true`.

The source-coverage test counts a line as excluded from Release only when an enclosing
branch is definitely inactive without `DEBUG` (`#if DEBUG`, `DEBUG && …`, the `#else` of
`!DEBUG`). Branches of other conditions, including the `#else`/`#elseif` of `#if os(macOS)`,
are treated as compiled.
