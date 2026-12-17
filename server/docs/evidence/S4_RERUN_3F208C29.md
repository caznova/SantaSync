# Scoped Recheck Evidence: `packfile::lifecycle` at `3f208c2`

2026-12-13. Exact server commit `3f208c2967d43539270f09addc6b17f8b081c27a` (tree `d74c5c20f089bf85714086ae697f6fa53578d81f`), branch `evidence/s4-rerun-3f208c29-tmxky2rlw`, evidence published without force. Scope: listener-free, non-low-space `packfile::lifecycle::tests` under a proven deny-network sandbox, plus offline locked clippy. No server launch, no listeners, no shared storage, NAS, or volume tests, no low-space runs, nothing on `main`, no deploy operations.

The server crates at `6f23a8a` and `3f208c2` are identical (0-line diff; `3f208c2` touches only `deploy/rc-config-preflight.py`, `deploy/test-rc-config-preflight.py`, and `docs/evidence/rc-6f23a8a/RECEIPT.md`). `crates/ssync-server/src/packfile/lifecycle.rs` was verified byte-identical between this tree and the tracked private source archive (`source.tar` SHA-256 `ce5e0cede73e72b0c4bc42a9259450cb5633e373116c7ddbee74f1e333c2c121`, matching the RC receipt).

## Retention follow-up

[Machine-checkable recovery record](S4_RETENTION_3F208C29.json): 21 distinct named `ok` results recovered from the retained `pipe_mxky2rlwb8su` task transcript and matched against this receipt at `7906d16a`. The transcript shows that the historical worker ran the compiled test binary directly under `sandbox-exec`; the Cargo command below is a reproduction recipe, not the literal recorded invocation. The two low-space cases were not run at `3f208c29` and are not counted.

At recovery, both the raw test binary and `lifecycle-21.log` were still present in local scratch. The binary matched its historical SHA-256, and the raw log matched the captured tool response after restoring one trailing newline. Neither raw file nor the full task transcript is published here; the JSON retains their digests and the sanitized results. No tests were rerun for this follow-up.

## Sandbox proof

Policy `(version 1) (allow default) (deny network*)` via `sandbox-exec`. A bind probe under the policy fails `Operation not permitted` (`BIND-DENIED`), proving sockets cannot be created. All test and clippy executions below ran under this policy. Scratch: `TMPDIR` and `CARGO_TARGET_DIR` in a private mode-0700 directory; `umask 077`. Raw logs live in the scratch directory and are not expected to outlive it; they are referenced by hash only.

## Exact results

`cargo test --locked --offline -p ssync-server --lib -- packfile::lifecycle::tests` with the two low-space cases excluded (see Reconciliation): **21 passed, 0 failed, 0 ignored, 353 filtered out, 11.51s**.

All 21 cases `ok`:

- `reclaim_refuses_an_untracked_segment_at_target_before_reserving`
- `reclaim_refuses_a_nonempty_rowless_segment_without_removing_it`
- `reclaim_refuses_a_poisoned_store`
- `reclaim_refuses_damage_waiting_for_repair_and_segments_without_superseded_damage`
- `a_crash_after_reserving_past_a_failed_first_append_reopens_cleanly`
- `readers_keep_their_pinned_inode_and_an_online_scrub_recaptures_across_a_reclaim`
- `reclaim_rewrites_only_superseded_damage_and_preserves_every_live_byte`
- `reclaim_after_a_rolled_back_rotation_keeps_the_boundary_gapless`
- `crash_during_the_copy_beside_an_unfenced_upload_reopens_cleanly`
- `an_abandoned_copy_beside_an_unfenced_upload_then_a_crash_reopens_cleanly`
- `queued_writer_at_survey_cannot_append_to_the_retiring_generation`
- `startup_removes_a_retired_leftover_and_scanners_never_open_a_retired_segment`
- `a_failed_copy_beside_a_fence_leaves_a_gapless_boundary`
- `rotation_during_the_copy_moves_past_the_copy_and_the_boundary_stays_gapless`
- `survey_classifies_records_from_the_pack_state_alone_and_applies_the_threshold`
- `two_uncommitted_segments_without_a_reservation_row_still_refuse`
- `uploads_and_fences_proceed_beside_the_reclaim_copy`
- `repair_and_mark_during_the_copy_keep_their_say`
- `interrupted_reservation_publication_poisoned_until_restart`
- `every_crash_cutpoint_reopens_to_the_same_live_set_and_the_reclaim_can_resume`
- `fenced_upload_beside_copy_survives_reclaim_publication_cuts`

The two new refusal regressions and the three rollback/rotation cases named in the follow-up scope are included above and pass.

Lint gates:

- `cargo clippy --locked --offline --all-targets -- -D warnings` — exit 0.
- `cargo fmt --check` — clean.

Provenance (SHA-256):

| Artifact | SHA-256 |
|---|---|
| `Cargo.lock` | `3d5c3861ebc87017b9ef09e63680ea07329c8494a2cec15ff54cd3537ea46a14` (matches the RC receipt) |
| test binary `ssync_server-0bf80bb0c91d7fa0` | `aa2518980ec37d79ceb748ed911e8fbd2150d351e37c44adcae00f19cd64f588` |
| `lifecycle-21.log` (rerun output) | (scratch, ephemeral) |

## Reconciliation with the prior 23-case log

Prior run `pipe_mxkwzc8b7ayj` (log SHA-256 `d8cebe0bccde3f4aea3775913c4d7c5bfc70559f55bf7751279271733abf5844`) executed all 23 `packfile::lifecycle::tests` at the test-identical `6f23a8a` tree: 23 passed, 0 failed, 12.21s, plus 4 focused `blobs::tests`, `cargo fmt --check`, and `cargo clippy --all-targets -- -D warnings` (exit 0).

- **21 of 23 rerun here with identical case names and identical results** (all `ok` in both runs). No discrepancy.
- **2 of 23 not re-executed — excluded by this follow-up's non-low-space scope**, not by failure: `policy_rewrites_at_most_one_eligible_segment_per_fence_and_skips_without_room` and `reclaim_reserves_room_like_an_upload_and_releases_it` are the suite's no-room (low-space) simulations; both hold `dir.bodies.admit(u64::MAX / 2, ...)` across a reclaim (`lifecycle.rs:1284`, `lifecycle.rs:2589`). Both were `ok` in the prior log. Their coverage (reservation release semantics and no-room policy decline) is unchanged in the tree and remains attested by the prior run.
- The prior run's 4 focused `blobs::tests` are not lifecycle cases and were not re-executed under this scope.
- `cargo fmt --check` and clippy were re-executed here and are clean; this rerun's clippy additionally ran `--locked --offline`.

## Ordering of empty rowless removal before reservation

`PackStore::start_reclaim` (`crates/ssync-server/src/packfile/lifecycle.rs:273`) orders its mutations as follows (line numbers at `3f208c2`):

1. **All refusals first, before any mutation**: namespace validation, poisoned, in-progress, and fenced-store checks (`lifecycle.rs:280-296`); survey and `account.reclaimable()` (`lifecycle.rs:297-309`).
2. **Collect rowless entries** — tracked segment files with no committed boundary row (`lifecycle.rs:316-321`).
3. **Verify every rowless entry is empty before removing any of them** (`lifecycle.rs:322-329`): no end row, zero length. A rowless file with bytes refuses `InvalidData` exactly as a start would, leaving every file and the boundary untouched (`reclaim_refuses_a_nonempty_rowless_segment_without_removing_it` asserts the stray bytes and boundary survive).
4. **Remove the verified-empty rowless files** (`lifecycle.rs:330-337`), poisoning the store if a removal fails.
5. **Compute the target number** past the remaining files (`lifecycle.rs:340-345`).
6. **Refuse an untracked file at the target name before reserving anything** (`lifecycle.rs:348`, `namespace.check_named`, `namespace.rs:156`): a reservation row is never published over a refusal (`reclaim_refuses_an_untracked_segment_at_target_before_reserving` asserts boundary and active are unchanged).
7. **Reserve last**: space like an upload (`lifecycle.rs:357-359`), then `reserve` publishes the `target 0` boundary row durably and moves the active past it (`lifecycle.rs:370`, `lifecycle.rs:401`); a failed publication poisons the store (`lifecycle.rs:415-423`).

Safety rationale:

- **Why removal before reservation:** the reservation row must sit exactly one past the last row to keep the committed boundary gapless. A rotated-but-empty rowless file still counted in `files` would push the target past its number and publish a row gap no start accepts (the defect fixed in `4d38f26`). Removing the rowless file first renumbers the target onto the gap-free frontier.
- **Why verify-all before remove-any:** the rowless file could hold real uncommitted bytes (a stray or a partial append). Verification-first fails closed before any destructive step; the removal loop then only ever unlinks provably-empty files — the same recovery a start performs at open, so a crash between removals is idempotent on reopen.
- **Why refuse the untracked target before reserving:** publishing `target 0` beside an untracked file would create a boundary naming a file the store did not create (the defect fixed in `6f23a8a`); `check_named(target, None)` refuses while the boundary is still untouched.
- **Name-swap races:** `namespace.remove_segment` re-validates the pinned descriptor and name before unlink (`namespace.rs:199-210`), so a swap between survey and removal is refused, never followed.

**Defect check:** no concrete defect found in this ordering at `3f208c2`. Points verified: verification is all-then-any (no partial removal precedes a refusal); a failed removal poisons rather than proceeding; the target is computed after removal so numbering stays contiguous; `check_named` precedes both `reserve_reclaim` and `reserve`, so no reservation row is ever published on a refusal path; a failed boundary publication poisons (`lifecycle.rs:415-423`); partial removal in step 4 is safe to repeat because the removed files are verified-empty rowless files a start would unlink anyway. Both regressions above pass at this commit.

## Linked receipts

- S4 re-gate receipt for the reclaim ordering fixes (`4d38f26`, `6f23a8a`): [`S4_REGATE_6010EDA.md`](S4_REGATE_6010EDA.md)
- S4 independent qualification: [`S4_INDEPENDENT_3E29CC7.md`](S4_INDEPENDENT_3E29CC7.md)
- Release-candidate image receipt for `ssync-server:rc-6f23a8a` (the image carrying these fixes): [`rc-6f23a8a/RECEIPT.md`](rc-6f23a8a/RECEIPT.md)

## Reproduce

From the worktree root at `3f208c2`, with `S` a private mode-0700 directory and the sandbox policy proven as above:

```sh
umask 077
export TMPDIR="$S/tmp" CARGO_TARGET_DIR="$S/target"
P='(version 1) (allow default) (deny network*)'
sandbox-exec -p "$P" cargo test --locked --offline -p ssync-server --lib -- \
  packfile::lifecycle::tests \
  --skip policy_rewrites_at_most_one_eligible_segment_per_fence_and_skips_without_room \
  --skip reclaim_reserves_room_like_an_upload_and_releases_it
sandbox-exec -p "$P" cargo clippy --locked --offline --all-targets -- -D warnings
cargo fmt --check
```
