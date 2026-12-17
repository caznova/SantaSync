# S4 reservation / maintenance-thread integrity recheck: `6010eda`

**Result: the original Gate 11 Probe 11A finding is resolved on this SHA; one separate, concrete defect in the reservation path was found, reproduced, fixed and covered. Not a deployment decision and not a native-durability or latency qualification.**

## Scope

- Base: `6010eda995f9b6f8bc8e465355cd184ebff85f16`, detached task worktree, clean before the first run.
- Finding under recheck: Gate 11 Probe 11A (`docs/PACK_STORAGE.md`, "Pack lifecycle"): a crash beside a concurrent append left a reclaim copy and a live tail that a start could not tell apart (`ambiguous uncommitted pack segment`). The follow-up added a durable target reservation row and a store-owned maintenance thread; `docs/PHASE3_SERVER_STATUS.md` kept an independent integrity re-gate of that fix open.
- Method: source trace of reservation, switch, recovery and maintenance synchronization, plus store-level unit cases only. Every case was read before it ran: private temp directory, records of about 1 KiB, rotation forced by a test seam instead of a 256 MiB fixture, no socket, no listener, no server process.
- Not done, by instruction: volume-fill tests, NAS runs, listener or loopback harness runs (`ssync-storage-q1 reclaim`/`crash`), main, deployment.

## Environment

arm64 Mac, macOS 27.0.1 (26A434), APFS `/dev/disk3s5` with 2.1 TiB free (41% used), Homebrew cargo/rustc 1.94.1 (`e408947bf`). Private mode-0700 scratch `/private/tmp/ssync-s4.ilcpbsre`, `umask 077`, `TMPDIR` and `CARGO_TARGET_DIR` inside it, `--locked --offline --no-default-features -j 4`.

Every build and test ran under `sandbox-exec -p '(version 1) (allow default) (deny network*)'`. The profile was probed before use: inside it TCP bind, TCP connect, UDP send and Unix-socket bind each failed with `Operation not permitted`, while a socket opened normally outside it.

## Source trace against the named finding

| Question | Finding at `6010eda` |
|---|---|
| Is the copy distinguishable from the live tail after a crash? | Yes. `start_reclaim` holds the append gate through the fence check, survey, `reserve` (durable `target 0` row, read back by the boundary publish), active advance to `target + 1`, file creation and source capture (`crates/ssync-server/src/packfile/lifecycle.rs`, `start_reclaim`, `reserve`). A start removes a file on a `0` row and treats only the highest rowless file as the tail (`crates/ssync-server/src/packfile.rs`, `open_locked`, the `ambiguous uncommitted pack segment` check and the leftover loop). |
| Can a failed reservation publish leave memory and disk apart? | No. A failed publish poisons the store before returning; memory adopts the row only after success. |
| Can an upload land on the reserved number? | No. The active segment moves past it under the gate; rotation only moves up. |
| Is the switch sufficient alone? | Yes. Under the gate it fences pending appends, rechecks the source boundary, eligibility and every copied location, then publishes one boundary (`source 0`, `target end`). A conflict abandons the target and keeps its `0` row; a failed publish poisons and unlinks neither generation. |
| Maintenance thread synchronization | One thread per store, a one-slot channel, policy turns serialized by the pack store's own gate and `reclaiming` marker, failures reported and never propagated to an acknowledged upload, joined on `Blobs` drop before the directory lease is released (`crates/ssync-server/src/blobs.rs`, `Maintenance`, `maintain`, `reclaim_packs`). The append, fence, reserve and switch paths read here all take the append gate before the state mutex. |

The stale "Known unsafe at Gate 11" paragraph in `docs/PACK_STORAGE.md` described the layout before the reservation row and is corrected in this change.

## Defect found: reservation numbered past a rowless empty segment

The reclaim target was numbered one past the highest open segment *file*. A rotation whose first append fails (staging hash mismatch, write error) or is rolled back after a read-back mismatch leaves an empty segment file with no boundary row. A reclaim that ran before the next successful append then reserved the number after that file and durably published a boundary with a missing row.

Effect on unmodified `6010eda` production code: the reclaim itself reports success, and the next start refuses the store with `ambiguous gap in committed pack segments`; a crash at any point after the reservation gives the same refusal. No acknowledged byte is lost or changed (the refusal is fail-closed), but the store stays down until an operator intervenes, and no approved repair exists for that layout. The trigger needs a failed first append on a fresh segment followed by a reclaim before any successful append, so it is rare, but both halves are ordinary error paths.

Fix (`start_reclaim`): under the gate, over a fenced store, a rowless segment file is removed before the target is numbered, exactly as a start removes it. A rowless file that holds bytes or has a pending end refuses the reclaim instead; a failed removal poisons the store.

Coverage added in `packfile::lifecycle::tests`:

- `reclaim_after_a_rolled_back_rotation_keeps_the_boundary_gapless`: rolled-back first append, full reclaim, boundary rows exactly `0 0` / `1 live`, reopen, all four blobs byte-exact, offline verify clean.
- `a_crash_after_reserving_past_a_failed_first_append_reopens_cleanly`: failed first append, simulated crash at the first copied record, boundary rows exactly `0 committed` / `1 0`, reopen, all four blobs byte-exact from the source segment, offline verify clean.

## Runs

| Run | Tree | Exit and result |
|---|---|---|
| `exact.log` | clean `6010eda` | nine cases, each 1/1 ok: the five lifecycle cases and four `blobs::tests` cases listed below. Run by the previous worker on this task before the handoff; its log is retained, its sandbox invocation was not re-observed by the author of this document. |
| `probe1.log` | `6010eda` production code + the first new test only | exit 101: `PackStore::open` fails with `ambiguous gap in committed pack segments` after a reclaim that returned success. |
| `red.log` | both new tests with the fix disabled | exit 101, 0/2: boundary rows `{0: 6432, 2: 0}` where `{0: 6432, 1: 0}` is required; reclaim created segment 2 where 1 is required. |
| `final-lifecycle.log` | fixed tree | exit 0, **21/21** `packfile::lifecycle::tests` (12.31 s). |
| `final-blobs.log` | fixed tree | exit 0 four times, 1/1 each. |
| `final-clippy.log`, `cargo fmt --check` | fixed tree | exit 0 (`--all-targets -D warnings`); exit 0. |

The nine cases tied to the original finding and the maintenance thread, all passing on clean `6010eda` and again on the fixed tree:

- `packfile::lifecycle::tests::crash_during_the_copy_beside_an_unfenced_upload_reopens_cleanly`
- `packfile::lifecycle::tests::an_abandoned_copy_beside_an_unfenced_upload_then_a_crash_reopens_cleanly`
- `packfile::lifecycle::tests::two_uncommitted_segments_without_a_reservation_row_still_refuse`
- `packfile::lifecycle::tests::interrupted_reservation_publication_poisoned_until_restart`
- `packfile::lifecycle::tests::fenced_upload_beside_copy_survives_reclaim_publication_cuts`
- `blobs::tests::a_crash_mid_copy_beside_an_acknowledged_upload_reopens_and_the_policy_resumes`
- `blobs::tests::the_put_that_trips_the_threshold_replies_while_the_rewrite_is_still_copying`
- `blobs::tests::a_batch_beside_the_copy_replies_at_once_and_its_policy_request_gets_its_own_turn`
- `blobs::tests::maintenance_turns_are_bounded_coalesce_and_resume_after_a_changed_source`

Reproduce from the worktree root, with `S` a private mode-0700 directory:

```sh
umask 077
export TMPDIR="$S/tmp" CARGO_TARGET_DIR="$S/target"
P='(version 1) (allow default) (deny network*)'
sandbox-exec -p "$P" cargo test --locked --offline --no-default-features -j 4 \
  -p ssync-server --lib -- packfile::lifecycle::tests
```

## Provenance (SHA-256)

Raw logs are in the scratch directory and are not expected to outlive it.

| Artifact | SHA-256 |
|---|---|
| `Cargo.lock` | `3d5c3861ebc87017b9ef09e63680ea07329c8494a2cec15ff54cd3537ea46a14` |
| `exact.log` | `2457f878d046a8e454b8ca057d4fe1a1535ee902537ae60596eba02d1130a54b` |
| `probe1.log` | `3a3d6193bdde02284c51a1d685f6424285d823f7c0815afb9877318869b744e8` |
| `red.log` | `8d92078dc2029a3c2c2f26316fca28b5a44b3c9a132e20801c72bf1dfca3a5af` |
| `final-lifecycle.log` | `812fe80ba6f2965dfadd4ecbc1d5d635f9296d05114c0ac880dd820a94ff856b` |
| `final-blobs.log` | `7b1364342bdd37c9d1b2d1affaf2f28603f77bcfc318d310de4b249527a56c15` |
| `final-clippy.log` | `e48da1ea1461139b39b24701e94a4ba3afbaeedde89a7e2bd4db93c94a05727e` |
| test binary (fixed tree) | `3cd33bd7eade22d7f232038aac1cb65bd19b945722fccec7f2cafefec0becb56` |

## Still open

- Crash cuts here are simulated in-process hooks. No real process kill timed at a reclaim hook, no power cut, flush/drop model, reboot or native Linux/NVMe run on this SHA.
- No latency or starvation measurement of the maintenance thread on this SHA: the loopback reclaim and crash harness runs need listeners and were out of scope. The `3e29cc7` harness numbers in `S4_INDEPENDENT_3E29CC7.md` are not carried over to this SHA.
- The rest of the `ssync-server` test suite and the other crates were not run in this recheck.
- A store already refused with `ambiguous gap in committed pack segments` by the defect above is not repaired by this fix; it prevents new occurrences only. No operator repair for that layout is approved.
- GC-candidate compaction remains unauthorized (`409 sweep_disabled`).
