# macOS mismatch-recovery XCUITest

`RecoveryUITests/testMismatchReviewCancelStaleAndExplicitLocalRecovery` drives the real Storage & Server UI and real NDJSON client. The app is built with `SSYNC_RECOVERY_UI_FIXTURE`: it uses only the Python helper embedded in its own executable (the `__TEXT,__ssync_helper` section, run as `/usr/bin/python3 -I -c <text>`; the bundle carries no helper file and no `Contents/Resources`), a fresh sibling `state` directory, in-memory preferences and a credential-free session store. Like the Queue fixture it compiles out the Keychain session store, the `SMAppService` login item and every initializer that reaches `UserDefaults.standard`, and links none of Network, Security, LocalAuthentication or ServiceManagement. The build has a unique bundle identifier and does not use a production daemon, vault, endpoint or Keychain. The fixture's simulated read-only vault starts unlocked in memory; no real unlock is performed or needed. The provider implements the version-1 recovery contract only (no fresh declaration or exact discard), and its audit records only method names and outcome codes, never requests, responses or confirmation nonces. It models record identity and consent, not Core's journal authentication or actual server behavior.

Interpreter trust is separate from helper provenance. The fixture's CDHash covers the helper text because it is a section of the signed executable; it does not cover the interpreter that runs that text. `/usr/bin/python3` is not an interpreter but Apple's `xcode-select` shim (`com.apple.dt.xcode_select.tool-shim-public`, owned by `root:wheel`, signed by `macOS Software Signing`, linking `/usr/lib/libxcselect.dylib`), which starts the `python3` of the host's active developer directory. That file is in no bundle and in no recorded digest. On the host this text was verified on (macOS 27.0.1) it is Xcode's `com.apple.python3` 3.9.6 under `/Applications/Xcode.app/Contents/Developer`; another Xcode or the command-line tools means another interpreter runs the same verified text. The runner proves that the resumed process is the signed fixture image and that the image contains exactly the committed helper. That the interpreter executes it faithfully rests on host system integrity (Apple's signing of the shim and of the selected toolchain, and SIP), not on anything `prepare-recovery.sh`, `run.sh` or the runner verifies. Redirecting the interpreter through the fixture's own environment is closed: the app starts the helper with `-I` (isolated mode: `PYTHON*` variables ignored, no user site-packages, and the current directory not on the module search path) and sets no environment of its own, and the fixture itself was spawned with exactly one variable (`SSYNC_QUEUE_ALLOW_RUN` or `SSYNC_RECOVERY_ADVANCE_HEADER`), so neither the shim nor Python finds a `DEVELOPER_DIR`, `PATH` or `HOME` to follow. Record `xcode-select -p` with the evidence of any GUI run.

The fixture build also compiles out the app's host network path monitor (`NWPathMonitor`, guarded by `#if !SSYNC_RECOVERY_UI_FIXTURE && !SSYNC_QUEUE_UI_FIXTURE` in `SsyncMacApp.swift`). A shipping app forwards every host path change to an unlocked helper as `set_network_class`; the provider deliberately does not model that call and audits it as `<unexpected>`, so a monitor left in the fixture build would flake the exact audit assertions below. An `<unexpected>` entry in a GUI audit is therefore a fixture-isolation defect, never a reason to model the call in `recovery-fixture.py`.

## Build and check without a GUI

Run from the repository root with a full, selected Xcode (macOS SDK, Swift tools) and working `/usr/bin/python3`. The deployment target is macOS 15 or newer. Pass an existing writable parent for disposable builds; the script creates a private, unique child on every invocation.

```bash
/usr/bin/python3 macos/SsyncMacApp/UITests/check-recovery-fixture.py -v
EVIDENCE=/Users/aof/work/ssync-server-work/mac-recovery-xcuitest-prep
mkdir -p "$EVIDENCE"
bash macos/SsyncMacApp/UITests/prepare-recovery.sh "$EVIDENCE"
```

Expect 32 headless checks (four prepared-root proofs skipped) and `** TEST BUILD SUCCEEDED **`. The checks cover the NDJSON contract with the helper run as text exactly as the app runs it, its refusal of a state path outside a prepared root, the provider's fail-closed refusal of `set_network_class`, the source contract that the network path monitor, the Keychain store, the login-item service and the standard-defaults initializer reach only shipping builds (never either fixture build), that the fixture define is passed only by `prepare-recovery.sh`, that preparation records the provenance keys the runner requires, that no script accepts the pointer residual, and binary separation on compiled stand-ins: a fixture is refused for any shipping name or framework, for the other fixture's wiring, for a missing, altered or foreign embedded helper, for a `Contents/Resources` directory, for a fixed bundle identifier and for any change after signing. Nothing from a GUI.

`prepare-recovery.sh` builds the fixture with the committed `recovery-fixture.py` linked in as a section, builds a standard release executable beside it, ad-hoc signs the fixture bundle, and refuses to continue unless the compiled fixture app contains no `NWPathMonitor` reference, no `Network.framework` link and no monitor queue label. `check-recovery-fixture.py <root> <release executable>` then proves the two builds apart (names, framework linkage, embedded helper byte-equal to the committed source, none in the release build) and writes `recovery-binary-proof.json` once: the bundle identifier, the strict-signature CDHash and the SHA-256 digests of the executable, `Info.plist` and embedded helper. Finally the script builds the runner and binds its generated `.xctestrun` to that fixture root, the CDHash (`SSYNC_RECOVERY_UI_CDHASH`) and the embedded helper digest (`SSYNC_RECOVERY_UI_HELPER_SHA256`). It does not start the app or run any tests, and it never sets `SSYNC_UI_POINTER_RESIDUAL`. Keep that root and its build products together in place. `run.sh` does the same for the Queue fixture (`queue-binary-proof.json`, `SSYNC_QUEUE_UI_CDHASH`); `check-queue-fixture.py` and `check-ui-selectors.py` are its headless checks.

To re-inspect what a preparation left, point the check script at the prepared root. These four proofs are skipped when the variable is unset; with it expect all 32 to run: the prepared fixture and release executables are still separate and the fixture embeds the committed helper, the runner records that bundle's CDHash and helper digest, the runner does not accept the pointer residual, and preparation started nothing.

```bash
SSYNC_RECOVERY_UI_ROOT=/absolute/path/to/ssync-recovery-ui.XXXXXXXX \
/usr/bin/python3 macos/SsyncMacApp/UITests/check-recovery-fixture.py -v
```

The runner's own headless checks (`VisibleWindowReopenGuardTests`, `InputResidualGuardTests`, `QueueFixtureProvenanceTests`, `RecoveryFixtureProvenanceTests`) launch, open and click no application and type nothing. `InputResidualGuardTests` calls the acceptance and keyboard guards with explicit values, and reads the runner's environment only to skip its launch-gate case when an acceptance is carried. Run them against the prepared roots with a scratch `HOME`, `CFFIXED_USER_HOME` and `TMPDIR`:

```bash
SSYNC_QUEUE_HEADLESS_PROOF_ROOT=/absolute/path/to/ssync-queue-ui.XXXXXXXX \
SSYNC_QUEUE_UI_CDHASH=<cdhash from queue-binary-proof.json> \
SSYNC_RECOVERY_HEADLESS_PROOF_ROOT=/absolute/path/to/ssync-recovery-ui.XXXXXXXX \
SSYNC_RECOVERY_UI_CDHASH=<cdhash from recovery-binary-proof.json> \
SSYNC_RECOVERY_UI_HELPER_SHA256=<sha256."recovery-fixture.py" from recovery-binary-proof.json> \
xcrun xctest -XCTest VisibleWindowReopenGuardTests,InputResidualGuardTests,QueueFixtureProvenanceTests,RecoveryFixtureProvenanceTests \
  "$ROOT/derived/Build/Products/Debug/QueueUITests-Runner.app/Contents/PlugIns/QueueUITests.xctest"
```

## Pointer and keyboard input are refused by default

XCTest synthesizes a click or scroll at a screen position and resolves that position itself when it sends; it cannot address an event to a process, and posting one to a PID directly needs an Accessibility grant these tests must not request. The runner therefore reads the target's screen point once, proves the window server shows a window of the owned PID topmost there, and sends only through `FixtureOwnership.dispatchPointer`, which immediately before the event proves the binding again, requires the target to still resolve to exactly that validated point and the point to still belong to the owned PID, and immediately after proves the owned process is still the live, unique fixture. Any difference refuses and nothing is sent.

The interval between that last check and XCTest's own event cannot be closed from the runner. For that reason every GUI test in this directory fails closed before starting anything (`pointerDispatchNotAccepted`) unless the runner's environment carries `SSYNC_UI_POINTER_RESIDUAL`, and an acceptance names exactly one prepared fixture:

```text
SSYNC_UI_POINTER_RESIDUAL=accepted-for-this-verified-gui-session:<cdhash>:<canonical prepared root>
```

`<cdhash>` is the CDHash the preparation recorded in `queue-binary-proof.json` or `recovery-binary-proof.json`; `<canonical prepared root>` is the root the preparation printed, verbatim (case included, no trailing slash). The launch asks for an acceptance before anything is verified, read or started, then verifies the bundle and requires the acceptance to equal the scope of that bundle, its canonical root and the CDHash it was just verified to carry, before anything is spawned (`pointerResidualOutOfScope` otherwise). The bare word on its own, which the earlier opt-in took and which carried from one prepared root to the next in the same shell, a value for another prepared root, for another build in this root or for a copy of the bundle elsewhere, and every other spelling are no acceptance at all. No script sets it. Only the operator of an independently verified safe GUI session (below) may accept that residual, for that one prepared fixture only:

```bash
ROOT=$(cd /absolute/path/to/ssync-recovery-ui.XXXXXXXX && pwd -P)   # Queue: the `Queue fixture evidence` root
proof=$ROOT/recovery-binary-proof.json                             # Queue: queue-binary-proof.json
cdhash=$(/usr/bin/plutil -extract cdhash raw "$proof")
[[ $cdhash =~ ^[0-9a-f]{40}$ ]]
runs=("$ROOT/derived/Build/Products/"*.xctestrun)
[[ ${#runs[@]} -eq 1 && -f ${runs[0]} ]]
/usr/bin/plutil -insert QueueUITests.EnvironmentVariables.SSYNC_UI_POINTER_RESIDUAL \
  -string "accepted-for-this-verified-gui-session:$cdhash:$ROOT" "${runs[0]}"
```

Without an acceptance for exactly that fixture the expected result of any GUI test is an immediate failure with no process started and no input sent: `pointerDispatchNotAccepted` at the launch when the runner carries none, `pointerResidualOutOfScope` at the launch when it carries one for another root or build.

Keyboard input carries the same residual. XCTest synthesizes a keystroke for whichever process the host has given keyboard focus and offers no way to address it to a process, so the same acceptance gates it and the default is refusal (`keyboardDispatchNotAccepted`). Every keystroke of `replaceScheduleTime` is sent through `dispatchKey`, and so only through `FixtureOwnership.dispatchKeyboard`, which immediately before the event proves the owned process again (live, unique and frontmost), requires the field typed into to exist, be hittable and enabled, and requires the owned PID to own the frontmost normal window, and immediately after the event proves the owned process still live and unique. Any difference refuses, nothing further is sent, and the sequence ends with that refusal. The new time is typed one digit per keystroke: `FixtureOwnership.scheduleDigits` refuses anything but exactly `HH:mm` in ASCII digits (`notScheduleTime`) before the field is clicked, and each of the four digits is its own `dispatchKey`, so these checks run before and after every digit, never once around a multi-character `typeText`. That narrows the check-to-event interval to a single synthesized key event; it does not close it. A focus change between the last check and the event, or within XCTest's delivery of one key, can still misdirect that one keystroke, and the check after it can only refuse further input, not undo it. No test source calls `typeKey` or `typeText` anywhere else; `check-ui-selectors.py` holds the pointer and the keyboard paths to that one dispatch each.

An acceptance is not a property of the desktop and never makes a shared or unverified GUI safe. It only names the one fixture whose irreducible check-to-event interval the operator has decided to accept; the click or keystroke still reaches whatever the window server, or keyboard focus, delivers it to. With an acceptance set, run the GUI tests only in an operator-isolated desktop (a dedicated VM or single-app session) where no other window, status item or notification can appear during the run. On a shared GUI the correct setting is none, and every GUI test must fail closed.

## Authorized GUI run only

- An authorized operator must already be in an unlocked, active local macOS desktop session with an accessible menu bar and enough room for the Vault Browser and its review sheet. Run from a terminal in that same GUI session (not a locked screen, an SSH-only session or a background agent).
- Xcode UI testing must already be permitted for the operator/runner by the host's policies. If the desktop is locked, UI automation is denied, or a permission/authentication prompt appears, stop and record the blocker. Do not unlock, change permissions, enable automation or work around a denial as part of this procedure.
- The operator has accepted the pointer and keyboard residual for exactly this prepared root and build, with the scoped value above; otherwise the test refuses before starting anything. An acceptance for another prepared root or build is refused like none.
- Use only a fresh prepared fixture root. Close any other sSync UI fixture and avoid other GUI tests or interaction during the run. Do not attach a real helper, use a production vault directory, provide credentials, or open the fixture manually before the test.

In Bash, set `ROOT` to the absolute `Recovery UI fixture root` printed at preparation time:

```bash
set -euo pipefail
ROOT=/absolute/path/to/ssync-recovery-ui.XXXXXXXX
runs=("$ROOT/derived/Build/Products/"*.xctestrun)
[[ ${#runs[@]} -eq 1 && -f ${runs[0]} ]]
[[ ! -e "$ROOT/recovery-audit.ndjson" && ! -e "$ROOT/advance-header" ]]
xcodebuild test-without-building -xctestrun "${runs[0]}" \
  -destination "platform=macOS,arch=$(uname -m)" -parallel-testing-enabled NO \
  -only-testing:QueueUITests/RecoveryUITests/testMismatchReviewCancelStaleAndExplicitLocalRecovery \
  -resultBundlePath "$ROOT/RecoveryUI.xcresult" 2>&1 | tee "$ROOT/gui-run.log"
```

The menu-bar test starts the fixture only through the owned launch (`launchOwnedFixture`: verified bundle, recorded CDHash and embedded helper digest, suspended spawn resumed only for that image) and sends pointer input only through `clickMenuBarItem`, `clickVisible` and `scrollVisible`, and every keystroke only through `dispatchKey` (above). It never calls XCTest's `launch`, `terminate`, a raw `click`, or a raw `typeKey` or `typeText`.

Expected assertions (not a claim of a GUI pass):

| Step | UI | Helper audit after the startup reads |
| --- | --- | --- |
| Inspect | Pending record shows a review with scope, generation, request ID, manifest, frozen sequence `73`, headers A/B, fingerprint and local-only warning, but no confirmation nonce. | `gc_capabilities: ok`, `gc_declare_inspect_mismatch_v1: review`; no mutation. |
| Cancel | Sheet closes, pending record stays and no success message appears. | No new entry at all. |
| Inspect again, then confirm after the test advances the helper header | The reviewed header B becomes stale while the sheet is open. The app says recovery was not confirmed and requires Refresh Pending State. | New review; then `gc_capabilities: ok`, `gc_declare_recover_mismatch_v1: stale` (`conflict` on the wire). No retries or fallback RPCs. |
| Refresh, inspect, and explicitly clear | The same pending snapshot returns; the fresh review shows header C and a changed fingerprint. Only explicit confirmation shows “The mismatched declaration was cleared on this Mac. Nothing was sent to the server.” | Refresh reads `pending`, then a fresh inspection. The last confirmation yields exactly `gc_capabilities: ok`, `gc_declare_recover_mismatch_v1: cleared`, `gc_capabilities: ok`, `gc_declare_pending: empty`. No declare, retry, discard, abort, sync or other remote operation. |

Keep `build.log`, `gui-run.log`, `RecoveryUI.xcresult` and `recovery-audit.ndjson` if produced. A passing run should report one test and zero failures; any permission, accessibility, sheet, locator or assertion failure is not a pass.

## Fixture-only visible-window path (not a menu-bar pass)

`VisibleWindowQueueUITests` and `VisibleWindowRecoveryUITests` drive the same fixtures and assertions without the status item, for hosts where it exists but is not hittable. They reopen the already-running fixture through Launch Services (the app's `applicationShouldHandleReopen` entry, as Finder or `open` would), verify the fixture's canonical path, PID, bundle identifier and foreground state, and click only existing, hittable elements of the fixture's own windows. They never click, hover or query the status item, interact with another application, or change the input source or other desktop settings. The visible Queue path records status item diagnostics without interacting with it. Their results are reported separately; `QueueUITests` and `RecoveryUITests` remain the only menu-bar evidence.

Before starting the Recovery fixture, `RecoveryUITests` and `VisibleWindowRecoveryUITests` fail closed unless the bundle is the one this preparation produced: it has no `Contents/Resources`; its executable is a thin Mach-O that links none of Network, Security, LocalAuthentication or ServiceManagement (a shipping build links all four), carries the Recovery wiring and none of the shipping or Queue names, and embeds a helper whose SHA-256 is the recorded one; and the strict bundle signature matches the recorded CDHash, which seals the executable (helper included) and `Info.plist`. A renamed or repackaged shipping binary, a Queue fixture or any other program signed into the bundle, a re-signed copy, a different embedded helper, a helper file added to the bundle, an edited plist, or a missing record is refused before any process is spawned. The fixture is then spawned suspended and resumed only if the kernel reports the same CDHash for the running image; otherwise it is killed and reaped before it executes. Every uniqueness check reads the kernel process table for processes executing the fixture binary and reads Launch Services only after draining the main run loop. Every click and scroll goes through `dispatchPointer` (above), a standard window is first given a bounded wait for the fixture's own activation before the frontmost rule is asked (nothing is activated or sent while waiting), every keystroke goes through `dispatchKeyboard` (above), and each is followed by a fresh proof that the owned process is still the live, unique fixture. The XCTest proxy is addressed by the per-preparation bundle identifier.

```bash
# Queue preparation is build-only; it prints a command for a separately verified safe GUI session.
bash macos/SsyncMacApp/UITests/run.sh "$EVIDENCE" VisibleWindowQueueUITests
# With a fresh prepare-recovery.sh root, as above:
xcodebuild test-without-building -xctestrun "${runs[0]}" \
  -destination "platform=macOS,arch=$(uname -m)" -parallel-testing-enabled NO \
  -only-testing:QueueUITests/VisibleWindowRecoveryUITests/testVisibleWindowMismatchReviewCancelStaleAndExplicitLocalRecovery \
  -resultBundlePath "$ROOT/RecoveryUI.xcresult" 2>&1 | tee "$ROOT/gui-run.log"
```

Queue preparation builds the fixture and a standard release executable in separate scratch directories without launching either. The release executable must directly link Network, Security, LocalAuthentication and ServiceManagement; the Queue fixture must link none of them. The proof records the fixture's bundle identifier, strict-signature CDHash, and SHA-256 digests of the executable, the helper embedded in it and `Info.plist`. Preparation also pins that CDHash in the generated `.xctestrun`, separately from the proof in the fixture root. Both Queue tests require a fresh root and recheck the canonical paths, signature, digests, embedded helper, absence of `Contents/Resources` and thin Mach-O linkage before spawning. The child starts suspended and is resumed only if its running image matches the verified CDHash.

The Queue menu-bar test does not require an accessory app to be frontmost for its status-item and popover clicks. Each element must still be hittable, and the topmost window at the click point must belong to the live, unique fixture PID. Standard window input still requires the fixture to be frontmost. A matching console UID alone does not establish a safe GUI session. Do not run either GUI test unless the current, task-owned console is independently verified unlocked and automation is already available without permission changes.

XCTest types text through the host keyboard layout. Both Queue tests edit only the digits of `HH:mm` fields with arrow and delete keys, preserving the colon, and close the Transfers window with its close button. Neither needs ⌘A, ⌘W or a typed colon, which XCTest drops under the Thai layout. A keystroke is synthesized like a click, for the focused process rather than a PID, and is refused by default under the same scoped acceptance (`keyboardDispatchNotAccepted`).
