# Q2 S3 resolution: disabled checkpoint and GC route status ordering

2026-12-10 — **Minimal justified correction implemented** on top of `dd45e8836421744c45c1f569c17077e2d4f47d6f` to resolve note S3 from `c9ab83c5d4e9908b4b793f8306d91ddc44aa7bb3` (`docs/evidence/q2-review-3e29cc7-02d73057-f15307c7/REVIEW.md`). Verification is offline, listener-free in-process Rust only; no NAS, Studio listener, `main`/deploy, shared Git refs, private logs, or Apple edits were touched.

## Reference pins

| Role | Commit |
|---|---|
| Parent under review (Q2 S1+S2) | `dd45e8836421744c45c1f569c17077e2d4f47d6f` |
| Source of Q2 S3 note | `c9ab83c5d4e9908b4b793f8306d91ddc44aa7bb3` |

## Contract comparison: requirements, observations, and ambiguities

| Stage / rule | Normative contract | Observation on `dd45e883` | Disposition |
|---|---|---|---|
| **1. Authentication (`401` / denial-budget `429`)** | `PROTOCOL.md` §2: every endpoint except `GET /v1/health` requires `Authorization: Bearer <token>` (`401 unauthorized`). §10 preamble: "Unless stated otherwise, every rule of sections 2, 3 and 8 applies." §10 discovery: "Unauthenticated: `401`. When both extensions are off: `404`." | `authorize` runs bearer authentication (and shared denial budget) before any route/feature decision, returning `401` (or `429` + `Connection: close` when denial budget is exhausted) on disabled checkpoint, disabled GC, and unknown routes alike. | **No change.** Auth-first is required by §2 and prevents unauthenticated feature-enablement disclosure. **Ambiguity noted:** §10 GC states "unauthenticated is `401`, a named read-only credential on a write route is `403`, any other non-operator is `404`, and a disabled GC is `404` before all of them." Read literally, "before all of them" could suggest unauthenticated `404` on disabled GC, which would contradict §2 and leak `--enable-gc`; keeping `401` first and disabled `404` before `403`/non-operator `404` preserves §2 and existing auth-first behavior. |
| **2. Upload classification (`Class::Upload`, `Content-Length` pre-check, upload concurrency cap)** | `PROTOCOL.md` §10: checkpoint and GC endpoints "exist only when the operator turns them on at startup." Checkpoint: "Disabled: `404` for every method and credential, decided before any role or publisher decision." `http/mod.rs:583-584` comment explicitly states the upload cap covers "**enabled** storage writes (checkpoint PUT, GC plan/marks/seal/sweep)." Unmounted routes (`PUT /v1/nonexistent`, `/v2/managed/...` on v1) are never classified as uploads. | Because `/v1/checkpoint` and `/v2/gc/...` are statically mounted in `router()`, `upload` in `http/mod.rs:586-599` matched them even when disabled. With `--enable-limits` on, an `rw` write to a disabled checkpoint or GC route hit the upload `Content-Length` pre-check (`411 length_required` / `400 bad_request`), called `observe_disk()`, entered `Class::Upload` (returning `429 upload_busy` and incrementing `upload_rejections_total` when upload slots were full, or briefly taking an upload permit when free) — diverging from `--enable-limits` off (`404`) and from unmounted routes (`404`). | **Fixed (minimal correction).** Compute `disabled_extension` in `authorize` and require `!disabled_extension` for `upload` classification. Disabled checkpoint/GC writes now skip upload `Content-Length` pre-checks, skip `observe_disk()`, and never enter `Class::Upload` or acquire/reject upload permits. |
| **3. Authenticated request-rate admission (`Class::Request`, `429 rate_limited`)** | `SERVER_CONTRACT.md` (Admission limits): with `--enable-limits`, the server enforces per-credential and global request token buckets. `PROTOCOL.md` §3: `429` denials exist whenever limits are enabled and are decided before anything is stored. Every unknown/unmounted route (`PUT /v1/nonexistent`, disabled `GET /v1/storage/features`) is subject to `Class::Request`. | `authorize` runs `limiter.admit(identity.slot(), Class::Request)` before the disabled-extension `404` check, charging 1 request token on admission and returning `429 rate_limited` (0 tokens debited) when the request bucket is exhausted. | **No change (clarified comment).** Exempting disabled routes from `Class::Request` would invent a 404 priority contrary to the admission contract and let authenticated callers bypass request rate limits. Updated the comment above the disabled-extension check in `http/mod.rs` so it accurately reflects ordering: after authentication and request-rate admission, and before role (`403`), header, and body decisions. |
| **4. Disabled `404` vs role (`403`), header, and body decisions** | `PROTOCOL.md` §10: disabled checkpoint and GC routes return `404` before `ro` `403` and before publisher/operator or body checks. | Disabled-extension check runs immediately after `Class::Request` admission and before `write && !identity.can_write()` (`403`) and `header_checks`. | **No change.** Preserved and covered by in-process tests for both `rw` and `ro` credentials. |
| **5. Audit stream (`request_end`)** | `SERVER_CONTRACT.md` (Audit stream): one `request_end` per authenticated request. | `Obligation::refuse` records every disabled-extension `404` and `429` once with its reply status and `pre_entry_denied`. | **No change.** Verified exactly once with unbroken request IDs across disabled `404`, `429`, and enabled-route controls. |
| **6. Enabled-route controls** | When `--enable-checkpoint` or `--enable-gc` is enabled, `rw` writes remain upload endpoints (`Class::Upload`: `411` without `Content-Length` with 0 token debit; `429 upload_busy` on saturation with 0 request-token debit per S1 `dd45e883`; handler `404` for non-publisher/non-operator once admitted), and `ro` writes remain `403 forbidden`. | Preserved unchanged when `disabled_extension` is `false`. | **Verified by in-process enabled-route control tests.** |

## Code changes

- `crates/ssync-server/src/http/mod.rs`: introduced `disabled_extension`, gated `upload` on `!disabled_extension`, and clarified the comment on the disabled-extension `404` gate.
- `crates/ssync-server/src/http/audit_tests.rs`: added `v1_with_config`, `hold_upload_permit`, and three listener-free in-process router test functions:
  - `disabled_extension_writes_ignore_upload_prechecks_and_upload_cap`
  - `disabled_extension_routes_spend_request_tokens_and_honor_rate_limits`
  - `enabled_extension_writes_retain_upload_admission_and_role_controls`

## Offline verification scope

All checks run offline (`--offline --locked`) without binding any TCP/Unix listener:
- `cargo test --offline --locked -p ssync-server --lib http::`
- `cargo test --offline --locked -p ssync-server --lib limits::`
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --offline --locked -- -D warnings`
- `git diff --check`
