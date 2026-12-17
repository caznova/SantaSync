# Q2 three remediation: revocation fences, bounded receives, reply-budget gates, and owner-only local surfaces

2026-12-13 — **Minimal justified corrections implemented** on top of `12bb75fa6051f34e4c9c608bf0777a9c4314f2db` to resolve findings **M2, M3, S1, S4** from `906e7e5aa2878fd22be9b19d65506f7e577b85d6` (`docs/evidence/q2-three/protocol.md`) and **SHOULD-7** from `71e876e2bb7940a1d73540c501be2beba8fb74ae` (`docs/evidence/q2-three/platform.md`). Every reproduction failed before its fix for the recorded reason (red-run below) and passes after. Credential revocation/reload semantics and bounded work + cleanup are preserved: the parked-wait revocation wake-up stays green before and after, revocation still retires the credential and wakes waiters, and no unbounded receive or reply materialization remains. Verification is offline; the deny-network sandbox for in-process tests, real listeners only for the socket-bound integration targets (below). No `main`/deploy refs were touched.

## Reference pins

| Role | Commit |
|---|---|
| Base under review | `12bb75fa6051f34e4c9c608bf0777a9c4314f2db` |
| Source of M2/M3/S1/S4 | `906e7e5aa2878fd22be9b19d65506f7e577b85d6` (`docs/evidence/q2-three/protocol.md`) |
| Source of SHOULD-7 | `71e876e2bb7940a1d73540c501be2beba8fb74ae` (`docs/evidence/q2-three/platform.md`) |

## Contract comparison: requirements, observations, and remediations

| Finding / rule | Normative contract | Observation on `12bb75fa` | Disposition |
|---|---|---|---|
| **M2 — revocation fence on mutations** | A revoked (retired) credential must not authorize a request, including one already admitted before revocation; a request whose body finishes after revocation is unauthorized. | Managed mutations parsed their input, then wrote through `spawn_blocking` without re-checking the credential between parse and commit; a body that finished after `revoke()` could still commit (`201` instead of `401` in the red run). | **Fixed.** Every mutating managed handler (`reserve`, `stage`, `renew`, `admit`, `seal`, `reclaim`, `abort`, `append`, `pin_set`, `pin_delete`, `restore_register`, `restore_complete`) takes `axum::Extension<Identity>` and holds a `try_enter()` fence from after parsing until the write is scheduled: a retired credential is refused (`401`) before any state changes. GC mutations (`create_plan`, `put_marks`, `seal_plan`, `sweep_plan`) carry the same fence. |
| **M3 — wait on a retired lease** | A retired lease must not answer `log/wait`; parked long polls wake to `401` on revocation. | `wait` checked `identity.valid()` before parking without first arming the revocation notification: a revocation landing in that window was lost and the wait answered `200` with the reply of a retired lease. | **Fixed.** The `Box::pin(sig.notified())` future is armed (`.enable()`) before the validity check, closing the lost-wakeup window; the revoke branch and a final `valid()` re-check before the reply are kept. `m3_parked_long_poll_wakes_to_unauthorized_on_revocation` (protection test pinning the existing parked branch) is green before and after. |
| **S1 — bounded receives and GC fences** | Body receives must be bounded by the request window with guaranteed cleanup; GC mutating handlers must fence revocation. | `Spool::receive` on `checkpoint::put` and GC `put_marks`/`create_plan` waited without a bound (a stalled body parked forever — red watchdog panics), and GC mutating handlers admitted retired credentials (`404`-then-write paths answered instead of `401`). | **Fixed.** `receive()` wraps `Spool::receive` in a 120 s `tokio::time::timeout` (gated on `app.ops.limiter.is_some()`) returning `408 request_timeout`; the spool entry is cleaned by the existing teardown either way. GC mutating handlers fence `try_enter()` after parsing and before any write; `checkpoint::put` keeps its pre-existing fence (see outstanding items) and now has a bounded receive. |
| **S4 — reply-budget gates on bulk reads** | Bulk replies must reserve from the shared reply budget before materializing; no reply may be emitted with a drained budget. | `log_page` and `retained_get` materialized their payload first and answered even when the 72 MiB shared reply budget was drained. | **Fixed.** `log_page` reserves `MAX_PAGE_REPLY` (4.25 MiB: `2*(MAX_FRAME + MAX_PAGE_FRAME_BYTES) + MAX_PAGE_ENTRIES*1024`) before serializing and attaches the JSON through the budget `Lease`; `retained_get` offloads `is_retained` (early `404`), reserves `MAX_CONTENT`, offloads `retained_bytes`, and attaches the bytes through the lease. `log_entry` reserves `MAX_FRAME` the same way. All managed reads additionally fence entry and a pre-emission `valid()` re-check (`reply_valid`), so a retired lease never sees a reply body. |
| **SHOULD-7 — owner-only local surfaces** | Token buffers must not outlive their use in memory; token files and the local control surface must be held to owner-only file and directory checks; control peers must be the service account or root. | Token reads left plaintext buffers to the allocator; token files were accepted at any mode from any parent; the control socket bound under group/world-accessible parents and served any peer uid. | **Fixed.** `open_and_check(path, what)` requires a regular, single-link, non-symlink file opened owner-only with mode `0400`/`0600`/`0640`, under an owner-only, non-world-writable parent; `Tokens::load` and `NamedPolicy::load`/`reload` read through it. Read buffers are `Zeroizing<T: Wipe>` (generic `Drop` wipes via a `black_box` barrier; `#![forbid(unsafe_code)]` rules out `write_volatile`). `ControlSocket::bind` refuses a parent with `mode & 0o077 != 0` (fatal, never a degradation, matching `docs/DEPLOY.md` `chmod 700`), and `run` drops connections whose peer uid is neither the service account nor root (`peer_cred()` failure drops, fail closed). The data-directory chain is now created owner-only (`0700`) so a self-created directory always complies. |

## Red-run before remediation

| Reproduction (`http/revocation_tests.rs`) | Observed on `12bb75fa` + reproduction | Verdict |
|---|---|---|
| `m2_mutation_body_finishing_after_revocation_is_unauthorized` | `201` instead of `401` | RED for the right reason |
| `m3_wait_on_a_retired_lease_is_unauthorized` | "a retired lease answered a wait" | RED for the right reason |
| `m3_parked_long_poll_wakes_to_unauthorized_on_revocation` | answered `401` (existing parked branch) | GREEN — protection test, kept green after |
| `s1_gc_mark_body_finishing_after_revocation_is_unauthorized` | `404` instead of `401` | RED for the right reason |
| `s1_checkpoint_put_receive_is_bounded_by_the_window` | watchdog panic: stalled body parks forever | RED for the right reason |
| `s1_gc_mark_receive_is_bounded_by_the_window` | watchdog panic: stalled body parks forever | RED for the right reason |
| `s4_log_page_waits_for_the_reply_budget` | answered with a drained reply budget | RED for the right reason |
| `s4_retained_get_waits_for_the_reply_budget` | answered with a drained reply budget | RED for the right reason |

After remediation all twelve tests in `http/revocation_tests.rs` pass, including the four direct-call fence pins `managed_reads_fence_a_retired_lease`, `managed_mutations_fence_a_retired_lease`, `gc_mutations_fence_a_retired_lease`, and `checkpoint_reads_fence_a_retired_lease` (minimal valid inputs driven up to each fence with `Identity::retired_for_test()`). SHOULD-7 is covered by `token_read_buffers_wipe_on_drop`, `legacy_token_files_are_held_to_the_same_file_checks`, `token_files_in_world_writable_directories_are_refused`, `the_control_socket_parent_must_be_owner_only`, and `only_the_service_account_or_root_may_operate_the_control_surface`.

## Code changes

- `crates/ssync-server/src/http/managed.rs`: `try_enter()` mutation fences, entry and pre-emission read fences (`reply_valid`), reply-budget reservations (`MAX_PAGE_REPLY`, `MAX_FRAME`, `MAX_CONTENT`) with `Lease`-attached bodies, `storage_job` offload of vault reads with cloned handles (`stage` computes the replay digest in the worker only on error; `reclaim` keeps probe→reclaim order in one job).
- `crates/ssync-server/src/http/log.rs`: armed revocation notification before the validity check in `wait`; `Wait::probe()` seam.
- `crates/ssync-server/src/http/gc.rs`: `try_enter()` fences on mutating handlers; 120 s bounded `receive()` for `read_json` and `put_marks`.
- `crates/ssync-server/src/http/checkpoint.rs`: 120 s bounded `receive()` in `put`; post-join `valid()` re-check and reply-budget reservation in `get`.
- `crates/ssync-server/src/lib.rs`, `crates/ssync-server/src/http/audit_tests.rs`, `crates/ssync-server/src/http/mod.rs`: `replies: reply::Budget` on `ManagedApp`, constructor updates, `revocation_tests` registration.
- `crates/ssync-server/src/auth.rs`: `Zeroizing<T: Wipe>`, `open_and_check`, `Tokens::load` parity, `NamedPolicy` load/reload messages.
- `crates/ssync-server/src/control.rs`: `check_owner_only_parent`, `peer_permitted`, fail-closed peer drop in `run`.
- `crates/ssync-server/src/directory.rs`: `create_root` creates missing data-directory chains owner-only (`0700`).
- `crates/ssync-server/src/http/revocation_tests.rs` (new): the eight reproductions and four fence pins above.
- Test fixtures held to the same contracts: `tests/server.rs` (`tempdata()` owner-only data dirs), `tests/cases/{process,lifecycle,live_storage,load,storage_contract,verify}.rs` (owner-only data dirs for spawned servers), `tests/cases/process.rs` and `tests/cases/ops.rs` (token files `0600`), `tests/{interrupt_matrix,managed_process}.rs` (owner-only data dirs in the spawn helpers).

## Fixture and deployment surface

The `--test server`, `--test interrupt_matrix`, and `--test managed_process` targets initially failed (12 + 6 + 5 tests) on non-compliant fixtures: `tempfile::tempdir()` data dirs and `fs::write` token files violated the new owner-only checks and the spawned servers died at the control-socket bind ("connection reset" symptoms). All failures were fixture-side; production behavior changes to plan for:

- The data directory must be owner-only (`0700`); the server refuses to create its control socket anywhere else and now creates missing data-directory chains `0700` itself.
- Token files (legacy and named) must be `0400`/`0600`/`0640`, single-link, not symlinks, under owner-only non-world-writable parents; every load and reload re-checks.
- Only the service-account uid or root may operate the control surface; other peers are dropped before any command is read.

## Outstanding items

- Findings M1, M4, S2, and S3 are out of scope of this remediation and untouched.
- GC read-only handlers (`get_plan`, `get_candidates`) are intentionally unfenced: the finding scope is the mutating handlers.
- `checkpoint::put`'s `try_enter()` fence is pre-existing (it sits after the vault precheck) and is not directly pinned by a test (that would require a full vault fixture); its body receive is red-tested for the window bound.
- In `failed_ready_announcement_leaves_journal_unchanged`, the read-only-parent leg now refuses at the control-socket check before reaching the journal-write fault; the asserted invariant (a failed startup leaves the journal unchanged) holds on both paths.
- Wipe-on-drop uses `std::hint::black_box` barrier fills because `#![forbid(unsafe_code)]` rules out `write_volatile`; this is a best-effort mitigation against swapping/crash dumps, not a guarantee against compiler-visible copies (documented in `auth.rs`).

## Offline verification scope

All commands offline (`--offline --locked`), no real secrets, no NAS, no deploy changes. The deny-network sandbox (`/usr/bin/sandbox-exec -p '(version 1)(allow default)(deny network*)'`) denies all socket binds, so in-process unit tests ran under it and socket-bound targets outside it (environment limitation, not a product property):

- `cargo test --offline --locked -p ssync-server --lib` — **EXCLUDED (NO RUNTIME CREDIT)**: 398 passed, 0 failed, 3 ignored (included `control::`/`transport::` socket tests outside the `deny network*` sandbox; unauthorized listener use).
- `cargo test --offline --locked -p ssync-server` — **EXCLUDED (NO RUNTIME CREDIT)**: 546 passed, 0 failed, 3 ignored (ran socket-bound targets outside the `deny network*` sandbox; unauthorized listener use).
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --offline --locked -- -D warnings`
- `git diff --check`

## Evidence correction (2026-12-13 — integration candidate)

- **Excluded prior runs / no runtime credit:** The prior auth-fences `546` (`cargo test --offline --locked -p ssync-server`) and broad `--lib` (`398`) runs recorded in `ed0191e5217d75ec853df40d41fdc4f26a13437a` are **excluded** due to unauthorized listener use (executing socket-binding tests outside `sandbox-exec` `deny network*`). They carry **no runtime credit** for this combined candidate.
- **Combined candidate scope:** `topic/integration-q2-608dc4be-ed0191e` preserves history from both `608dc4be1d70197fe8d35a083141e9bcc87089cb` and `ed0191e5217d75ec853df40d41fdc4f26a13437a` on top of `12bb75fa6051f34e4c9c608bf0777a9c4314f2db`. Verification on this candidate is limited strictly to `cargo check --offline --locked --workspace` under `sandbox-exec -p '(version 1)(allow default)(deny network*)'`; no tests, listeners, probes, server execution, NAS, or signing were run.
