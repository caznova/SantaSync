# Scoped durable GC pending identity

Core owns declaration identity, serialization, persistence and validation. FFI
exports the same record and operations; platforms must not reconstruct identity
from a successful report, wire interception or the encrypted database.

- `gc_declare_pending() -> Option<GcPendingSnapshot>` reads only the current
  configuration's durable journal. It sends nothing and never creates, migrates,
  settles or removes a journal. Missing is `None`; corruption is an error.
- `gc_declare_retry_if_current(snapshot)` compares scope, configuration generation,
  manifest, request ID and frozen head before any capability probe or write, then
  resumes only that existing declaration under the same GC lock. No minting.
- `gc_declare_cancellable(cancel: CancelToken) -> GcInspection` (Core:
  `Vault::gc_declare_cancellable(&self, cancel: &CancelToken)`; FFI:
  `gc_declare_cancellable(cancel: Arc<CancelToken>)`) is the additive
  cancellable form of `gc_declare`, which is unchanged. Identity rules are
  identical: a pending declaration of the current scope/generation is resumed
  exactly (same request id, manifest, head and page split) and never replaced;
  a stale one (moved head or header) is `Conflict` before any remote call or
  local write. Only with nothing pending is a new declaration frozen, and its
  journal transaction commits before the first mutating request (plan create)
  is sent. `cancel` is the shared sticky `CancelToken` and covers the GC-lock
  wait and writer-lane wait (a queued caller gives up without acquiring), the
  capability probe, the head read, the freeze (its page scan stops, and the
  open→commit section is fenced, so a cancelled freeze persists no
  declaration and nothing is written after `cancel()` returns),
  DNS/connect/send/header/body on a private transport, and retry backoff.
  Post-freeze journal writes are fenced as below; once `cancel()` returns
  nothing more is sent or written. Work stays on the caller's thread; lock
  also interrupts it (`Cancelled` or `Locked`) and keys are released
  promptly. A create/marks/seal that the server accepted but whose reply was
  withheld is not recorded after cancel; `gc_declare_pending` shows the
  retained identity, and the next `gc_declare[_cancellable]` or
  `gc_declare_retry_if_current[_cancellable]` replays it exactly. The result
  of a cancelled call is `Cancelled`.
- Scope binding of a fresh freeze: the freeze re-derives the GC context under
  the writer lane (which every header publication — background sync,
  password change — and reconfiguration also takes) and refuses with
  `Conflict`, before any journal is opened or created, unless scope,
  generation, journal path and vault header equal the context the caller
  validated. A background sync that moves the scope between validation and
  freeze can therefore never cause a journal write under the old or the new
  scope, nor a send. `gc_declare_discard_if_current` holds the writer lane
  from its compare to its delete, so a concurrent header publication is
  ordered after it. Regression: `crates/ssync-core/src/tests/gc_scope_bind.rs`.
- `gc_declare_retry_if_current_cancellable(snapshot, cancel)` (additive; the
  uncancellable form is unchanged) performs the same five-field compare plus
  context/head validation under the same GC lock, and resends only the frozen
  request. `cancel` is the shared sticky `CancelToken`: a queued caller gives up
  waiting for the GC lock; capability discovery, DNS/connect/send/header/body
  run on a private transport whose sockets the token shuts down; retry backoff
  wakes on cancel. Every journal write (open/rollback, plan, sealed, settle) is
  fenced against `cancel()`, which waits out a bounded in-progress write, so
  once `cancel()` returns the journal is final and nothing more is sent. All
  work stays on the caller's thread (no detached task keeps keys/journal).
  An ambiguous remote completion is never recorded after cancel: the pending
  snapshot is retained and the next retry replays the exact identity. Lock
  also interrupts the call. The result is `Cancelled`.
- `gc_declare_forget_if_current(snapshot)` compares the same fields, including the
  current catalog head, under the GC lock and writer lane, then clears locally.
  No network/abort/sweep. A stale or missing snapshot is `Conflict`, not success.
- `gc_declare_discard_if_current(snapshot)` (additive) is the exact-identity
  form of explicit discard. Under the GC lock and writer lane it checks the
  unlocked session, scope, generation, journal authentication, frozen vault
  header, manifest, request ID and *frozen* head. It applies **no current-head
  fence**, so a stale-head record can be removed on purpose. The identity is
  read again and deleted in one immediate journal transaction, so a replacement
  record is never removed. Nothing is sent and no journal is created. Missing,
  settled (completed report), foreign or replacement records are `Conflict`.
  Core's older `gc_declare_discard()` also uses the writer lane and a no-create,
  atomic compare; it refuses a mismatched header.
- The earlier pair-only retry remains source-compatible and searches only the
  current scope/incarnation. New callers should pass the full snapshot.

Scope is a vault-keyed fingerprint of the stored normalized endpoint, bearer and
canonical header. The opaque fingerprint does not expose credentials. Each
successful `configure` replacement rotates a random durable generation in the
**same store transaction** as its settings, even an identical replacement or
A→B→A. Failed replacements roll back that generation. Reads of an old store use
its initial incarnation without schema writes. Lock/unlock and process reopen
retain the generation. Configuration probes remain cancellable/overtakable;
only publication serializes with GC, not the probe.

New encrypted journals use `gc-declare-scoped-<scope>-<generation>.db` and keys
bound to both scope and generation. Other incarnations are neither adopted nor
cleaned by snapshot/retry/forget. The legacy `gc-declare.db` and its sidecars are
never opened, migrated, retried, removed or rewritten by these paths, including
Core's scoped-journal reset cleanup. Old pending plans may remain server-side;
forget/replacement is not a server abort, and a new declaration can receive busy.

The snapshot can display a pending declaration after the catalog advances, but
that stale head cannot authorize retry or conditional forget. Intentional local
remediation uses `gc_declare_discard_if_current(snapshot)` (exact identity) or
the existing Core explicit discard. A completed
report settles its journal; its pair is therefore not a pending retry token.

## Recovering a mismatched frozen header (local only)

`gc_declare_mismatched()` inspects only the current scoped journal. Recovery
requires an unlocked session, an installed header that matches the session and
verifies with its master key, and ciphertext and identity marker authenticated
by the key for this endpoint, bearer, header and configuration generation. A
filename, old ETag or operator assertion is not proof. Only a pre-plan record
(no plan ID, not sealed) with a well-formed but different recorded header hash
is eligible. Its metadata, counts, contiguous sorted unique live IDs and digest
must validate. A matching-header record is ordinary pending work, not recovery.

Display the returned identity and both hashes. Only on fresh operator approval
pass that exact record and its confirmation to `gc_declare_recover_mismatched`.
Do not persist confirmations or recover automatically. Reinspection supersedes
the prior token; a recovery attempt consumes it in that session. The action
revalidates the current context, metadata and row digest inside the writer lane,
compares the fingerprint and deletes in one no-create immediate transaction.
A replacement, a changed session or a failed check requires fresh inspection.

This removes only the local frozen body; it neither proves which historical
header produced the bad hash nor authorizes replay. No remote call is made.
The next deliberate declaration freezes anew with a new request ID. A lost
create reply may have left a remote plan busy until expiry. If binding or
integrity cannot be proved (including an unscoped journal or a scope that is
no longer current), leave it untouched; there is no fallback reset or downgrade.

On macOS, `gc_capabilities.mismatch_recovery_version == 1` adds a separate
contract without changing the ordinary GC actions version. The UI requests
`gc_declare_inspect_mismatch_v1` explicitly and displays the exact identity,
fingerprint and both hashes in a review sheet (never the nonce). Only the
confirmation button sends `gc_declare_recover_mismatch_v1` with every returned
field verbatim. The helper forwards the record and nonce to Core; it does not
read or derive journal identity itself. Both RPCs are local and ordered with
lock and reconfiguration. No older RPC is a fallback. The UI drops the review
on cancel, refresh, lock or any recovery attempt. If the result is unconfirmed,
refresh the local pending state before acting; another recovery requires a fresh
inspection and confirmation. Declaring anew is always a separate action.

## Reproducible tests

```sh
cargo test --locked -p ssync-core -p ssync-ffi
cargo clippy --locked -p ssync-core -p ssync-ffi --all-targets -- -D warnings
cargo build --locked -p ssync-ffi --lib --example binding_fixture
out=$(mktemp -d)
cargo run --locked -p ssync-ffi --features bindgen --bin uniffi-bindgen -- \
  generate target/debug/libssync_ffi.dylib --language python --no-format --out-dir "$out"
ln -s "$PWD/target/debug/libssync_ffi.dylib" "$out/libssync_ffi.dylib"
SSYNC_FIXTURE="$PWD/target/debug/examples/binding_fixture" PYTHONPATH="$out" \
  python3 crates/ssync-ffi/tests/gc_snapshot_contract.py
SSYNC_FIXTURE="$PWD/target/debug/examples/binding_fixture" PYTHONPATH="$out" \
  python3 crates/ssync-ffi/tests/binding_contract.py
```

Cancellation fixtures (`crates/ssync-core/tests/cases/checkpoint_cancel.rs`,
`checkpoint_declare_cancel.rs`) wrap the remote in a latch transport that
stalls one exchange before or after the server commits it until the call's
transport interrupt fires, counting any post-cancel send. They cover pre-send
cancel, accepted-but-withheld create/marks/seal, queued GC lock, vault lock
and exact replay, with journal bytes and server counters compared at cancel.

The new Rust fixtures obtain identities through public Core calls and assert all
remote counters and journal bytes unchanged on rejection. The generated-binding
fixture uses a disposable real HTTP test peer and a recording proxy that drops
seal replies; it does not extract identity from requests or SQL. It tests reopen,
exact retry, each mismatch dimension, replacement/ABA, missing, local forget and
stale-head zero-send rejection, then exact stale-head discard. The discard
fixtures (`checkpoint_discard.rs`) cover absent and completed-report refusal,
each mismatch dimension, moved head, header change, lock, replacement
(post-discard and new incarnation), a one-winner race, a race against
replacement minting and a discard queued behind a completing retry. No platform source or persistent user vault is used.
