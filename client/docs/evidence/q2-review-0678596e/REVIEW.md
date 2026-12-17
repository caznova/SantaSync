# Q2 independent review: client `0678596e`, server `02d73057`

Reviewed 2026-12-08 against sanitized ledger `348babf`
(`docs/evidence/FINAL_DELIVERY_LEDGER_F76BE38D_02D73057.md`, server repo).

## Candidates

| Item | SHA | Notes |
|---|---|---|
| Client cumulative | `6d810a6d` | merge of `75e0e601` + `6691d1e7`; re-merging reproduces its tree, no hand edits |
| Client lint-only | `30677bcd` | differs from `6d810a6d` only in `crates/ssync-writer/tests/cases/recovery.rs` (+2/-2, test-only) |
| **Client consolidated** | **`0678596e`** | `--no-ff` merge of `30677bcd` into `6d810a6d`; tree `1e806774c6f8c305c90cc0042bb875c7fa3828b6` |
| Client diff base | `f76be38d` | 43 files, +2670/-92 to the consolidated candidate |
| Server | `02d73057` | production code identical to `3119ed0`; vs `087b036`/`3e29cc7` only a new test in `packfile/lifecycle.rs` |

Commits after `0678596e` on this branch add only files under this directory.

## Gates (rustc 1.94.1, Swift 6.4.2, macOS host)

Neither repo has CI workflows, so "required CI" means these local commands.

| Gate | Tested on | Result |
|---|---|---|
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | client tree `1e806774` | pass |
| `cargo test --workspace --locked` | client tree `1e806774` | pass: 1008 passed, 0 failed, 33 ignored |
| `cargo fmt --all --check` | client tree `1e806774` | **fail** (F2) |
| `macos/`: clippy strict | client `0678596e`, clean tree | pass |
| `macos/`: `cargo test --workspace --locked` | client `0678596e`, clean tree | pass: 85 passed, 0 failed, 2 ignored |
| `macos/`: `cargo fmt --all --check` | client `0678596e` | **fail** (F2) |
| `swift test` in `macos/SsyncMacApp` | client `0678596e`, clean tree | pass: 384 tests in 37 suites, plus 5 tests in 3 suites |
| `cargo fmt --all --check`, clippy strict, `cargo test --workspace --locked` | server `02d73057` | all pass: 551 passed, 0 failed, 0 ignored |
| Strict clippy, `-p ssync-writer`, with `recovery.rs` as in `6d810a6d` | `0678596e` with that one file swapped (= tree of `6d810a6d`) | **fail** (F1) |
| Sibling-generation probe (below) | `0678596e` + `sibling-generation-probe.patch` (test-only) | pass |

The first workspace test run was killed by the host part-way and is not counted; the
tally above is from a complete second run. The macOS gates were run twice with the
same result; the second run started and ended on a verified clean tree.

Not run: `ios/native`, `android/native`, `ios/SsyncIOSKit` tests, Android Gradle tests.

## Findings

### F1 (MEDIUM, resolved by the consolidated candidate): `6d810a6d` fails strict lint
`clippy::type_complexity` at `crates/ssync-writer/tests/cases/recovery.rs:513`. The
cumulative candidate does not pass the required lint gate on its own; the test-only
fix in `30677bcd` is necessary. `0678596e` passes.

### F2 (LOW, open): `cargo fmt --all --check` fails
- Root workspace, 5 files. Four are unchanged since `f76be38d` and already fail there:
  `crates/ssync-cli/examples/device_replacement.rs`,
  `crates/ssync-core/src/{folder_sync/mod.rs,policy.rs,tests.rs}`.
- **Introduced by the candidate:** `crates/ssync-core/tests/cases/pins.rs:433`
  (one tuple in an `assert_eq!`; the file is clean at `f76be38d`).
- `macos/` workspace: 7 more files under `macos/daemon`. Six are unchanged since
  `f76be38d`. `rpc.rs` has one changed line in the range, and `rustfmt --check` on
  its `f76be38d` revision reports the same five hunks (lines 167, 174, 190, 205, 782)
  as on the candidate, so all macOS drift predates the candidate.

Formatting only. Left unfixed so the published tree is the one the gates ran on.

### F3 (LOW, open): writer evidence manifest is stale for `recovery.rs`
`crates/ssync-writer/evidence/writer-qual/SHA256SUMS` records `65658a5a...` for
`tests/cases/recovery.rs`, which is the file at `6d810a6d`. The lint fix changed the
file to `433c26e0...` without updating the manifest, so `shasum -c` fails on that one
entry at both `30677bcd` and `0678596e`. The other 10 entries verify. The logs in that
directory were therefore produced against the pre-lint-fix test file; the difference is
a local type alias.

### F4 (LOW, integration): `PinProgress.stored_bytes` must ship in lockstep on mobile
The field was added in core, FFI, the daemon RPC and `docs/CLIENT_API.md`.
- macOS app decodes it as optional and falls back to comparing steps when it is
  absent, so it tolerates an older daemon.
- iOS (`storedBytes` non-optional) and Android (positional constructor argument
  inserted second) need regenerated bindings built together with the new core.
  Neither native build was run here.

### F5 (NOTE): superseded stages leave unreferenced blobs
When a source file is edited between two undone appends, the blobs already uploaded
for its earlier content stay on the server unreferenced: one per superseded stage in
the probe. Nothing referenced is lost. Whether anything reclaims these was not checked.

### No finding: protocol compatibility
`f76be38d..0678596e` changes nothing in `docs/PROTOCOL.md`, `docs/FORMAT.md`,
`crates/ssync-format`, `crates/ssync-testserver` or `crates/ssync-cli`. The client's
`docs/PROTOCOL.md` is byte-identical to the server's at `02d73057` (blob `e9ac1a66`).
The `ssync-net` changes (`http.rs`, `remote.rs`) are client-side upload-admission
bookkeeping: the refusal code is now kept alongside the retry floor. No request or
response shape changed.

### Reviewed without finding
- Writer undo (`state.rs`, fix `2dabb7e0`): stages are restored for every source
  whose content generation still matches, not only for sources named in the receipt.
- Writer dispatch (`upload.rs`): waiting for the serial slot is no longer charged to
  the busy budget; a refusal reports the code that set the floor.
- Daemon `upload_cooldown.rs`: a shared floor set by `rate_limited` is reported as
  `RateLimited`; a floor recorded without a code still reports `upload_busy`.
- Core `transfer/driver.rs`: focus is checked before the preview PUT, including for
  empty files.

These were read in the diff and are covered by the passing suites; they were not
separately probed, except writer undo.

## Sibling-generation probe

The uncovered claim was writer recovery when sibling files change generation between
undone appends. `sibling-generation-probe.patch` (SHA-256 `7c41c6d1...fdce72`) adds
one test: 1016 files, 1008 staged, 4 jobs, the append cut as uncertain in two
consecutive runs, with source edits in between. It is not part of the candidate tree.
Output is in `sibling-generation-probe.log`; it passed in 15.36s.

| Scenario | PUTs in run B | Total PUTs | Stored | Referenced | Excess |
|---|---|---|---|---|---|
| double cut, no edits | 1008 | 1016 | 1016 | 1016 | 0 |
| sibling edited before second cut | 1009 | 1017 | 1017 | 1016 | 1 |
| sibling edited, then reverted | 1009 | 1018 | 1018 | 1016 | 2 |
| receipt file edited before second cut | 1009 | 1017 | 1017 | 1016 | 1 |

In every scenario the excess set equals exactly the superseded stages of the edited
file. No stage was lost by either undo, no pre-change blob ID was reused, there were no
duplicate PUTs and no referenced blob was missing.

## Older-SHA evidence, not re-verified here

In-tree logs under `crates/ssync-writer/evidence/writer-qual/` and
`docs/evidence/macos-import-floor/` were produced on other hosts and earlier SHAs
(client bases `8c51b4a3`, `f76be38d`, `5f9e2d7e` and others named in `EVIDENCE.md`).
They are covered here only to the extent that the gates above pass on `0678596e`.

## External venue blockers (out of scope, not run)

- Q1 100k-file run
- NAS venue
- Power-cut durability
- Physical iPhone
- iOS and Android native builds and device tests (see F4)
- W4 / S1 venue items in the ledger
- main / deploy

None of these was rerun or re-verified by this review.
