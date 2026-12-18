# sSync for Mac

A native macOS app (SwiftUI, macOS 15+) for an sSync vault: a menu bar extra for quick status and actions, and
a full **Vault Browser** window for browsing, searching, previewing, pinning and managing storage. It does no cryptography itself. All vault
work (keys, encryption, the local index, sync, uploads, the Finder mount) runs in the Rust helper
`ssync-mac-daemon`. The app starts the helper and talks to it over its stdin/stdout.

```
┌──────────────────────────── SsyncMac.app ────────────────────────────┐
│  SsyncMacApp (SwiftUI MenuBarExtra + Window "vault-browser")          │
│    RootView ─ SetupView / LockedView / DashboardView / SettingsView   │
│    VaultBrowserWindow ─ Sidebar / Files / Search / Offline Pins /     │
│                         Storage & Server / Inspector                  │
│        │                                                              │
│  SsyncMacCore                                                         │
│    VaultViewModel ── vault state machine (setup, unlock, lock, sync)  │
│    VaultBrowserViewModel ── folders, search, thumbnails, preview,     │
│                             pins, space reserve (memory only)         │
│    DaemonClient   ── spawns the helper, NDJSON JSON-RPC over pipes    │
│    KeychainSessionStore ── session key behind Touch ID + locked mark  │
│    AutoLockController   ── sleep / screen lock / idle / quit          │
│    AppPreferences       ── device settings (UserDefaults)             │
│        │ stdin/stdout, one JSON object per line                       │
│  ssync-mac-daemon --state-dir ~/Library/Application Support/sSync     │
│    (ssync-core: encrypted store.db, blobs, sync, import, mount)       │
└───────────────────────────────────────────────────────────────────────┘
```

## Layout

| Path | Contents |
|------|----------|
| `SsyncMacApp/Package.swift` | Swift package, Swift 6 language mode, `.macOS(.v15)` |
| `SsyncMacApp/Sources/SsyncMacCore` | Library: models (`Models.swift`, `VaultModels.swift`), `NDJSONCodec`, `DaemonTransport`, `DaemonClient`, `SessionKeyStore`, `KeychainSessionStore`, `AppPreferences`, `AutoLockController`, `VaultViewModel`, `VaultBrowserViewModel` |
| `SsyncMacApp/Sources/SsyncMacApp` | The `@main` SwiftUI app (`MenuBarExtra` with `.menuBarExtraStyle(.window)`, plus `Window("sSync Vault", id: "vault-browser")`) and its views |
| `SsyncMacApp/Tests/SsyncMacCoreTests` | Unit tests (Swift Testing) |
| `scripts/build-app.sh` | Builds the helper and the app and assembles `build/SsyncMac.app` |

## Persistent upload queue (preview)

Open **Transfers > Persistent Queue** to queue local files into the current browser folder. **Run Queue**
starts a drain manually (the helper can run multiple groups in one call). **Run Automatically** opts in for the current unlock; while the app is running,
it checks the helper's admission decision for runnable jobs about every five seconds, including when
Transfers is closed. Turning it off stops future automatic checks; an already-started run drains all
queued jobs, including jobs added while it runs. Lock the vault to stop further dispatch; already-sent
writes cannot be recalled. Lock, quit and read-only access disarm automatic checks. Opening another folder changes the
driver's focus (new picks target the current folder; existing jobs keep their destination). The existing
Upload Files and Finder flows are unchanged.

A failed or cancelled row can be retried with the same source or replaced with a new file. A replacement
starts a new job rather than reusing receipts from the old file. Queue metadata is encrypted locally.
The helper still reopens verified paths; it does not receive security-scoped bookmarks, store a copy
of the source, or guarantee access if the path, file identity or permissions change.
This is an **unsandboxed experiment**, not sandbox support: retaining a picker URL in the UI does not
authorize the already-running helper. An entitled release needs a helper-side authorized handoff and
rebind after lock (including queued rows), tested with real Powerbox-selected files. UI leases are
bound to job identity: duplicate picks and done/removed/replaced rows release access; failed/cancelled
rows keep it for Retry until lock/reset/helper exit. Scope tests inject grants and do not prove sandbox access.

Lock, shutdown and EOF retire the driver independently of an already-sent blob write. Explicit per-job
cancel settles when Core yields; any already accepted writes are not rolled back. Cancelling a Swift
`Task` waiting on an RPC is not a server cancel. Use `transfer_cancel` for a queue row.

`transfer_enqueue`, `transfer_list`, `transfer_run_queue`, `transfer_cancel`, `transfer_resume`, and
`transfer_remove` operate on the persistent queue. `durable_transfers_changed` carries `{jobs}`;
`durable_transfer_progress` carries `{bytes_done, bytes_total}` for a Core group, not an individual job.
**Queue Policy** saves pause and Wi-Fi/Ethernet-only preferences on this Mac. The app monitors the
system network path and reapplies these settings on unlock. **Schedule...** edits up to 32 daily UTC
windows (start inclusive, end exclusive); an earlier end wraps midnight, `24:00` is end-only, and no
windows means all day. Schedule windows stay in app memory, are reapplied on unlock, and are not saved
across app restarts. The helper also remembers its RPC settings across lock/unlock within one process.
The schedule does not cover the legacy one-shot Upload Files path. The rate settings reach the legacy
and Core lanes, but that is not a single aggregate cap across both lanes.

Run the queue UI smoke test on a logged-in Mac with Xcode UI automation enabled:
`bash macos/SsyncMacApp/UITests/run.sh`. It drives the real SwiftUI app using a synthetic
NDJSON helper and an isolated app bundle, with no real vault. It does not test source access, real
clock transitions in Core, or real transfers; the separate `RealDaemonDurableTests` Swift suite
exercises the scheduler against the actual helper when given the loopback test peer and daemon path.

`/usr/bin/python3 macos/SsyncMacApp/UITests/check-ui-selectors.py -v` is a headless source check (no
app, no GUI): every accessibility identifier the UI tests query is declared by the app, the popover's
`open-transfers` entry is unconditional, and a status item is clicked only once it is hittable. It is
not a GUI pass. If the status item exists but never becomes hittable, the menu bar is hiding or
overlapping it; that is a host desktop condition for the console owner, not a test defect.

## Protocol with the helper

Every line in either direction is one UTF-8 JSON object followed by `\n`.

- Request: `{"id": <u64>, "method": "<name>", "params": {...}}`
- Reply: `{"id": <u64>, "ok": true, "result": {...}}` or
  `{"id": <u64>, "ok": false, "error": {"code": "<code>", "message": "<text>"}}`
- Event (no `id`): `{"event": "<name>", "data": {...}}`

Methods (67):

- Vault lifecycle (18): `status`, `probe_server`, `init_vault`, `configure_and_join`, `unlock_password`,
  `unlock_recovery_key`, `unlock_session_key`, `export_session_key`, `mount`, `unmount`, `sync_now`,
  `import_folder`, `flush_uploads`, `storage_stats`, `clear_cache`, `lock`, `reset`, `shutdown`.
- Wave 24 (13):

| Method | Params | Result |
|--------|--------|--------|
| `list_children` | `parent_id`, `sort` (`name`\|`mtime`\|`size`\|`taken_at`), `descending`, `offset`, `limit` | `{items: [VaultNode], total}` |
| `get_node` | `id` | `VaultNode` |
| `ancestors` | `id` | `{items: [VaultNode]}` (first folder under the root down to the parent) |
| `search` | `query`, `offset`, `limit` | `{items: [VaultNode]}` — names of files and folders only |
| `thumbnail` | `id` | `{data_b64: String?}` (JPEG) |
| `read_file_preview` | `id`, `max_bytes` | `{data_b64, size, mime, truncated}` |
| `export_file` | `id`, `dest_path` | `{ok}` |
| `set_pinned` | `id`, `pinned` | `VaultNode` |
| `list_pins` | `offset`, `limit` | `{items: [PinInfo], total}` |
| `pin_download_step` | `max_bytes` | `{downloaded_bytes, stored_bytes, remaining_bytes, remaining_files, failed_files, done}` |
| `set_space_reserve` | `bytes` | `{reserve_bytes}` |
| `evict_cache` | `bytes_to_free` | `{freed_bytes}` |
| `update_connection` | `url`, `token`, `device_name` | `{server_url, device_name}` |

- File Explorer (7):

| Method | Params | Result |
|--------|--------|--------|
| `check_upload_conflicts` | `local_paths: [String]`, `parent_id`? or `remote_dir`?, `sync` | `{parent_id, total_files, total_bytes, items: [ExpandedUploadItem], conflicts: [UploadConflictItem]}` |
| `upload_file` | `local_path`, `parent_id`? or `remote_dir`?, `relative_path`?, `conflict_policy` (`skip`\|`overwrite`\|`keep_both`), `thumbnails`, `job_id` | `{job_id, status (uploaded\|overwritten\|skipped), node: VaultNode, head_seq}` |
| `cancel_upload` | `job_id`? (none = all) | `{cancelled}` |
| `create_folder` | `parent_id`, `name` | `VaultNode` |
| `rename_node` | `id`, `new_name` | `VaultNode` |
| `delete_nodes` | `ids: [String]` | `{deleted_count, head_seq}` |
| `move_nodes` | `ids: [String]`, `target_parent_id` | `{moved_count, head_seq}` |

- Trash & Version History (12):

| Method | Params | Result |
|--------|--------|--------|
| `version_history_limit` | — | `{max_versions}` (1..=50, default 5) |
| `set_version_history_limit` | `max_versions` | `{max_versions}` |
| `trash_nodes` | `ids: [String]` | `{trashed_count, head_seq}` |
| `list_trash` | `offset`, `limit` | `{items: [TrashItem], total}` |
| `restore_trash_nodes` | `ids: [String]` | `{restored_count, head_seq, restored_nodes: [VaultNode]}` |
| `purge_trash_nodes` | `ids: [String]` | `{deleted_count, head_seq}` |
| `empty_trash` | — | `{deleted_count, head_seq}` |
| `list_node_versions` | `id`, `limit`? | `{items: [NodeVersionInfo]}` |
| `list_deleted_nodes` | `parent_id`?, `query`?, `offset`, `limit` | `{items: [DeletedNodeSummary], total}` |
| `restore_node_version` | `id`, `version_seq` | `{node: VaultNode, head_seq}` |
| `read_node_version_preview` | `id`, `version_seq`, `max_bytes` | `{data_b64, size, mime, truncated}` |
| `export_node_version` | `id`, `version_seq`, `dest_path` | `{ok}` |

- Security (2):

| Method | Params | Result |
|--------|--------|--------|
| `change_password` | `current_password` **or** `recovery_key` (exactly one), `new_password` | `{ok}` |
| `rotate_recovery_key` | `current_password` **or** `recovery_key` (exactly one) | `{recovery_key, vault_id, unconfirmed, warning?}` |

- Mac Client V2 (5):

| Method | Params | Result |
|--------|--------|--------|
| `read_file_range` | `id`, `offset`, `length` | `{data_b64, offset, size, mime, eof}` (decrypted slice, in memory only) |
| `export_nodes` | `ids: [String]`, `dest_dir`, `job_id`? | `{job_id, exported_files, created_dirs, bytes_written}` (folders recursively) |
| `cancel_export` | `job_id`? (none = all) | `{cancelled}` |
| `server_stats` | — | `{protocol, server_version, vault_initialized, blob_count, blob_bytes, log_head, log_bytes, disk_free_bytes?, disk_total_bytes?, disk_warning?, last_scrub_ms?, scrub_corrupt_count?, waiting_polls?, health_live?, ops?: ServerOpsStats}` |
| `set_transfer_limits` | `max_upload_bps`, `max_download_bps` (0 = unlimited) | `{max_upload_bps, max_download_bps}` |

`ServerOpsStats` = `schema`, `active_uploads`, `upload_limit`?, `rate_rejections_total`,
`upload_rejections_total`, `audit_dropped_total`, `disk_state`, `disk_available_bytes`?, `disk_warning_bytes`,
`disk_sample_age_s`?, `scrub_enabled`. All three new `server_stats` fields are optional: an older server omits
them and the app shows the existing rows only.

- Server maintenance (6):

| Method | Params | Result |
|--------|--------|--------|
| `storage_features` | — | `{supported, checkpoint?, max_checkpoint_bytes?, gc? ("plan"\|"sweep"), gc_sweep?}` |
| `checkpoint_trust` | — | `{trusted}` |
| `set_checkpoint_trust` | `allow` | `{trusted}` (session only, reset on lock) |
| `publish_checkpoint` | — | `{outcome (published\|superseded\|empty\|not_current\|unverified\|diverged\|too_large\|unresolved\|unsupported), seq?}` |
| `gc_live_preview` | — | `{live_ids, cursor}` (local only) |
| `gc_declare_fresh` (legacy name `gc_declare`) | — (fresh declarations only, cancellable by `lock`; `conflict`, with nothing sent, while one is pending) | `{plan, state, head, declared_ids, pages, digest, candidate_count, candidate_bytes, candidates_truncated, candidates: [{id, bytes}], sweepable, reason?, marked_ids?, epoch?, expires_at?, not_before?, manifest_digest?}` or `{outcome: "not_current"\|"unsupported"}` |

- Phase 2: plan discard and managed §11 sweep (5):

| Method | Params | Result |
|--------|--------|--------|
| `gc_declare_discard_exact` (legacy name `gc_declare_discard`) | `scope`, `generation`, `manifest`, `request_id`, `head` (required; the legacy name also accepts none) | `{discarded: true}` (local only: nothing is sent or deleted); `conflict` unless the params name exactly the pending declaration |
| `managed_sweep_pending` | — | `{items: [{manifest, request_id, created_s}]}` (local journal; reclaims will resume) |
| `managed_sweep_preview` | — | `{supported, manifest?, sealed_at?, total_bytes?, entries?: [{id, generation, state, length}]}` (seals; reclaims nothing) |
| `managed_sweep_confirm` | `manifest` | `{outcome (done\|unsupported\|absent\|retired\|grace_pending\|executed), receipt?: {manifest, request, reclaimed_at, reclaimed_bytes, entries: [{id, target, length, generation}]}}` |
| `managed_sweep_cancel` | `manifest` | `{cancelled, manifest, request_id}` |

- Scoped GC pending snapshot (3), over Core's `gc_declare_pending` /
  `gc_declare_retry_if_current_cancellable` / `gc_declare_forget_if_current` (`docs/GC_PENDING_SNAPSHOT.md`):

| Method | Params | Result |
|--------|--------|--------|
| `gc_declare_pending` | — | `{pending: {scope, generation, manifest, request_id, head} \| null}` (local; sends nothing. Writes nothing, with one exception Core documents: a hot rollback journal left by a process that died mid-commit is played back first) |
| `gc_declare_retry` | `scope`, `generation`, `manifest`, `request_id`, `head` | the `gc_declare` reply for exactly that frozen declaration; `conflict` if the snapshot is stale before sending or if the catalog moves during retry, even after the server accepts the create; `cancelled` when the vault locks meanwhile |
| `gc_declare_forget` | `scope`, `generation`, `manifest`, `request_id`, `head` | `{forgotten: true}` (local only: no server abort, nothing deleted); `conflict` when stale, including a frozen head the catalog has moved past |
| `gc_capabilities` | — | `{version: 1, fresh_declare: true, exact_discard: true, cancellable_declare: true, mismatch_recovery_version: 1}` |
| `gc_declare_inspect_mismatch_v1` | — | `{record: null}` or `{record: {...pending, recorded_vault_etag, current_vault_etag, fingerprint, confirmation}}`; local and session-bound |
| `gc_declare_recover_mismatch_v1` | the complete exact inspected record | `{recovered: true}` only when Core consumes the live confirmation and clears the authenticated mismatched record locally |

The snapshot is opaque: the app reads it only from `gc_declare_pending` and sends it back whole. A `busy`
refusal or lost reply during `gc_declare` leaves the encrypted journal frozen; the Storage pane then shows
*Retry Pending Declaration* (never mints a new request id) and *Forget on This Mac* (allowed read-only).
A conflict with the same snapshot still pending does not reveal whether the server accepted the request.
A plan may remain on the server until expiry, even if the declaration is later cleared on this Mac.
Reconfiguring the connection rotates the generation, so an old snapshot can no longer be retried or forgotten.
*Inspect for Header Mismatch* is a separate local action. If Core finds an eligible pre-plan record, the
review sheet identifies it and shows both header hashes before asking to clear only that local record. No
plan is aborted, no files are deleted, and no declaration is sent automatically. The helper must advertise
`mismatch_recovery_version: 1`; there is no fallback. A refused or unconfirmed recovery requires a fresh
inspection and explicit confirmation. Core owns all authentication and the single-use nonce.

Lock safety and identity, as the helper enforces them for every caller (not only this app):

- `gc_declare_retry` is the only way to resume a pending declaration. It runs Core's cancellable retry under
  the helper's session cancel token and is not a FIFO barrier: `lock` cancels it, closes its connection even
  while the server withholds the reply, and is acknowledged without waiting for the peer. The journal keeps the
  exact identity, so the next retry replays the same request id.
- `gc_declare_fresh` (and its legacy name `gc_declare`) runs Core's `gc_declare_cancellable` under the same
  session cancel token. It is still a FIFO barrier, but `lock` cancels the token before it waits on the
  barrier, so a fresh declaration whose reply the server withholds is cancelled, its connection closed and
  `lock` acknowledged without waiting for the peer; the frozen identity survives for an exact retry. It never
  reopens a frozen journal: while a declaration is pending it answers `conflict` after a local read, before
  any capability probe or GC call. That read is a guard; Core's own call re-validates under its GC lock,
  never replaces a frozen declaration and fails a stale one closed.
- `gc_declare_discard_exact` (and the legacy `gc_declare_discard` with params) runs Core's
  `gc_declare_discard_if_current`: the identity is re-read and deleted in one journal transaction under the
  GC lock and writer lane, so it clears exactly that pending declaration and never a replacement, also when
  the catalog has moved past its frozen head (where retry and forget answer `conflict`): that is its one
  remaining use. The versioned name requires the snapshot. The legacy name with no params is the old call:
  `{discarded: true}` when nothing is pending, `conflict` when something is. A partial or retyped snapshot is
  `invalid_argument`.
- Versioned, fail-closed contract: `SSYNC_MAC_DAEMON` can point a development build at any helper, so the
  app never
  assumes a matched pair. It sends GC declare and discard only on the versioned names above, which every
  earlier helper refuses as an unknown method (`invalid_argument`, nothing done; an older helper would
  answer the legacy names by resuming a frozen journal uncancellably or by clearing whichever journal is
  current). It enables *Declare* and the stale-head discard only when `gc_capabilities` answers exactly
  `version` 1 with the matching flag; a missing method, an error, a malformed reply or any other version
  disables them and the Storage pane says so. The contract is re-read after the Declare confirmation and
  before the discard fallback. Retry and forget keep their exact snapshot compare on every helper.
- A completed report has settled its journal and is not an identity for anything. The Storage pane shows no
  action on it. *Declare Current Live Set…* is disabled while a declaration is pending or its state is
  unknown, and the view model reads the pending state again after the confirmation, so a dialog opened
  earlier cannot send a declare. *Forget on This Mac* sends `gc_declare_forget`; only if that is refused, the
  helper answers the v1 contract and it still reports exactly the same snapshot does it send
  `gc_declare_discard_exact` with that snapshot.
- Not covered here: background sync can install a new vault header outside the RPC queue. Core's two calls
  bind check and action inside their own lock, but a deterministic Core-level interleave test for that scope
  change is a separate Studio track; the FIFO and IPC tests above do not prove it.

`configure_and_join` also sends `trust_checkpoint` (bool, default `false`): when true the first sync may start
from the server's signed checkpoint instead of replaying the whole log. The Setup page offers it only in *Join
Existing Vault* mode, as an opt-in checkbox that starts off. `status` / `state_changed` may add `read_only`
(bool, omitted = `false`); the app also treats any `forbidden` reply as read-only until lock, reset or a token
change. `total_bytes` / `length` in a sealed manifest are declared (logical) sizes; `reclaimed_bytes` in the
receipt is the sum of the receipt entries' declared lengths: the Core receipt carries no physical byte count,
so the physical space the server freed (which can be smaller) is not reported.

`export_progress` reports a running `export_nodes` job: `job_id`, `phase` (`preparing`\|`exporting`\|`done`\|
`cancelled`\|`failed`), `files_done`, `files_total`, `bytes_done`, `bytes_total`, `bytes_per_second`,
`file_name`?, `message`?. `status` may add `max_upload_bps` and `max_download_bps`. `server_stats` accepts
`protocol` as a number or a string. The app sends `set_transfer_limits` after every unlock (best effort, so an
older helper without it still unlocks) and whenever a limit changes.

`change_password` needs the vault unlocked. It re-wraps the vault key under the new password on the server;
files are not re-encrypted and the recovery key stays the same. `wrong_password` means the current password or
recovery key did not match; `cancelled` means another device changed the password first (sync and retry).
Other devices keep accepting the old password until their next sync. In Swift the proof is the
`PasswordChangeAuth` enum (`.currentPassword` / `.recoveryKey`), so a request with neither or both cannot be
built; `description` never contains any of the secrets.

`ExpandedUploadItem` = `local_path`, `relative_path` (folders expanded by the helper, keeping the dropped folder's
name), `size`, `mtime_ms`, `kind`. `UploadConflictItem` = `local_path`, `relative_path`, `local_size`,
`local_mtime_ms`, `local_kind`, `conflict_kind` (`same_name`\|`kind_mismatch`), `likely_identical`, `existing:
VaultNode`. A `kind_mismatch` (file vs. folder) can only be skipped. `upload_progress` carries the `job_id` of
the `upload_file` call, may add `file_name`, and has the phase `cancelled` besides `preparing`, `uploading`,
`committing`, `done` and `failed`.

`VaultNode` = `id`, `parent_id`, `name`, `display_name`, `kind` (`dir`\|`file`), `size`, `mtime_ms`, `mime`,
`width`, `height`, `duration_ms`, `taken_at_ms`, `has_thumb`, `pin` (`none`\|`pinned`\|`inherited`), `local`
(`none`\|`partial`\|`full`). The root folder id is `00000000000000000000000000000000`. `PinInfo` = `node`,
`file_count`, `total_bytes`, `local_file_count`, `local_bytes`. `init_vault` may add `unconfirmed`,
`served_vault_id` and `warning`; `status` may add `free_bytes`, `space_reserve_bytes` and `pin_count` (all
optional, so older helpers still decode).

Mount mode: `mount`, `unlock_password`, `unlock_recovery_key` and `unlock_session_key` send `mount_mode` next to
`mount_path`:

| `mount_mode` | Finder shows the vault as |
|--------------|---------------------------|
| `folder` (default) | a normal folder at the mount path (`~/sSync`), mounted with `nobrowse`, so no network drive appears on the Desktop or under Locations |
| `drive` | a mounted network drive on the Desktop and under Finder *Locations* |

`status`, the `mount_changed` event and the `mount` and `unlock_*` results may report the active `mount_mode`.
The field is optional: when an older helper omits it, or sends a value this build does not know, it decodes as
`nil`. A change takes effect at the next mount; *Remount Now* applies it right away (`unmount`, then `mount`).

Events: `state_changed`, `sync_update`, `upload_progress`, `export_progress`, `mount_changed`, `error`.

Error codes: `not_configured`, `locked`, `wrong_password`, `network`, `unauthorized`, `protocol`, `not_found`,
`invalid_argument`, `corrupt`, `no_space`, `io`, `cancelled`, `mount_failed`, `already_mounted`, `internal`,
`forbidden` (the token is valid but read-only for this operation), `upload_busy` (server upload
capacity exhausted; optional `retry_after_ms`).

Upload admission respects `upload_busy` Retry-After for both manual and automatic durable runs,
and legacy `upload_file` calls. The helper returns the **remaining** delay without touching the
server while its gate is active. The app displays a countdown on Run Queue; legacy batches pause
and require Retry/Resume in Transfers, rather than falsely promising automatic retry. Missing or
shorter delays never shorten a live deadline. Success clears expired timing only, so an older
in-flight success cannot erase a newer denial. Delays use monotonic clocks (not calendar time),
round up at the IPC boundary, and are bounded to ssync-net's one-hour maximum.

Only an in-memory timestamp survives lock, session retirement, helper loss (in the app), and
reset/vault switches. It conservatively holds a newly selected endpoint until expiry too. No key,
credential, endpoint, filename, source scope, or transfer row is retained for this purpose. A full
app **and** helper process restart loses this timing; it is deliberately not persisted to disk.
Already-admitted operations can finish; the gate does not recall sent writes or change Core's
internal Retry-After-aware attempts. `import_folder` shares admission at its RPC boundary.

The Mac durable caller opts into Core's per-invocation `Defer` policy so a single-blob
`upload_busy` is returned on the first refusal; Core's default remains `RetryInline` for
other callers. The extracted caller contract test and pinned real-server harness cover the
Mac-specific behavior. Real-server regression (isolated temporary data, no deployment):
```sh
SSYNC_SERVER_BIN=/path/to/ssync-server SSYNC_DAEMON_BIN=/path/to/ssync-mac-daemon \
  python3 macos/scripts/test-upload-cooldown-real.py
```
The upload-cooldown startup/dispatch harness supports Python 3.9+. Run it and the real-server
regression with the server and daemon binaries built from the intended revisions. The VFS real-server
harness separately requires working macOS NFS mounts and must fail, not skip, if unavailable.
See `macos/scripts/test-upload-cooldown-harness.py`, `macos/scripts/test-upload-cooldown-real.py`,
`macos/scripts/test-firstbusy-caller-extracted.py`, `macos/scripts/test-firstbusy-caller-real.py`,
and `macos/scripts/test-vfs-upload-cooldown-real.py`.

The parameter and result fields for each method are in `SsyncMacCore/IPCCodec.swift` (`DaemonRequest.params`)
and `SsyncMacCore/Models.swift`. `NDJSONCodecTests` checks the exact bytes of every request line. Requests can
overlap; replies are matched by `id`. When the helper exits, every waiting request fails and the window shows
"helper unavailable" with a Try Again button.

Finding the helper. A shipping (Release) build runs only `SsyncMac.app/Contents/MacOS/ssync-mac-daemon`,
verified to resolve inside the app bundle without a symlink escape; `SSYNC_MAC_DAEMON`, `SSYNC_MAC_STATE_DIR`
and relative build-output paths are compiled out (`#if DEBUG`). In development builds, first match wins:

1. `$SSYNC_MAC_DAEMON` (used as given, even if missing, so the error names it)
2. `SsyncMac.app/Contents/MacOS/ssync-mac-daemon`
3. `../target/release/ssync-mac-daemon`, then `../target/debug/ssync-mac-daemon`, relative
   to the working directory and to the executable's folder

The state directory is `~/Library/Application Support/sSync` (mode 0700). Development builds may set
`SSYNC_MAC_STATE_DIR` to use another one.

## Security model: no plaintext at rest

- **Vault data.** Everything the helper keeps under the state directory is encrypted with the vault keys
  (see `docs/CLIENT_API.md` §4). The app writes no vault data to disk: no file names, thumbnails or file
  contents. Decrypted files are seen only through the mount, which the helper serves from memory and from
  encrypted caches.
- **Secrets in transit.** Passwords, bearer tokens and recovery keys go from a `SecureField` straight into a
  request on the helper's stdin pipe. They are not stored, not logged and not part of any `description`
  (a test checks this). The app keeps the recovery key from `init_vault` in memory only until the user
  confirms it is saved. A copy of the key is marked `org.nspasteboard.ConcealedType` and
  `org.nspasteboard.TransientType`. These markers are advisory requests under the voluntary
  nspasteboard.org convention, not an enforced control: they ask clipboard managers not to archive the
  entry and ask for it to be kept out of history and sync, but nothing guarantees that every macOS version
  (including Universal Clipboard) or every third-party tool honours them, and this has not been tested
  across OS versions or tools. Any process that can read the general pasteboard can read the key while it
  is there. The app clears its copy when the user continues, when the sheet goes away (including a lock),
  at normal app termination (not after a crash or force quit), and after 60 seconds — unless the
  pasteboard has changed in the meantime, in which case it is left alone. Clearing does not recall a copy
  another device or tool has already taken.
- **Touch ID session.** After a password or recovery key unlock with "Remember with Touch ID" on, the app calls
  `export_session_key` and stores only that 32-byte key, as a Keychain generic password:
  - service `io.acaz.ssync.mac.session`
  - `kSecAttrAccessibleWhenUnlockedThisDeviceOnly`, never synced or backed up
  - access control `SecAccessControlCreateWithFlags(…, .biometryCurrentSet, …)`. Enrolling a new finger
    invalidates the item. On a Mac without Touch ID the flag is `.userPresence`, which asks for the login
    password instead.

  An ad-hoc signed development build has no `keychain-access-groups` entitlement, so it cannot use the data
  protection Keychain (`errSecMissingEntitlement`). Only development builds (`#if DEBUG`) may then fall back
  to the login Keychain with the same accessibility; every read of such a fallback item demands an explicit
  Touch ID / Mac password confirmation through `LAContext` before any key byte is returned, including after
  a cold restart — the decision comes from the tier each read hits, never from in-memory state. Shipping
  builds fail closed instead: `errSecMissingEntitlement` is an error, and a session key is never stored
  without access control. Sign with a Developer ID and a keychain access group to get the hardware-enforced
  gate.
- **Local NFS mount exposure (Q2 finding SHOULD-6: outstanding).** The vault is served to the Finder over a
  loopback NFSv3 mount. The random 32-hex export capability is passed to `/sbin/mount_nfs` in argv, where
  other local accounts can read it via `ps` during the mount call, and the loopback NFS endpoint is plain
  TCP that authenticates no peer UID (no `LOCAL_PEERCRED`-style check). A same-host process under another
  login account could race the mount window for the capability and obtain file handles to the unlocked
  vault; the mount handshake is disabled once `mount_nfs` returns, which narrows the window but does not
  close it. No risk acceptance is authorized, including for a "single-user Mac" threat model; the code
  does not check that the Mac has a single user. SHOULD-6 remains open until the exposure is mitigated,
  for example by replacing the mount with FileProvider or using an authenticated local transport with
  no argv-borne capability. Until then, do not rely on the mount being private on a Mac with other login
  accounts.
- **Lock vs. Lock & Require Password.** *Lock Now* (and every automatic lock) calls `lock` on the helper.
  The helper unmounts and erases the keys from its memory. The Touch ID session stays saved, so the next
  unlock can use Touch ID. *Lock & Require Password* also forgets the session. It does two independent things:
  it deletes the Keychain item, and it stores a "locked" mark in `UserDefaults`. A session is offered only when
  the mark is absent **and** the item exists, so an item that could not be deleted is never used again. The
  next start retries the deletion. If both steps fail, the unlock page says the saved session stays usable
  until a later lock succeeds.
- **The vault always ends locked.** If `lock` fails, the app stops the helper process, which erases its keys,
  and starts a new one. If the helper exits, the app shows the vault as locked. When the app quits, it writes
  `lock` and then `shutdown` to the helper and waits up to 5 s for it to exit before terminating it.
- **Automatic lock** (`AutoLockController`): `NSWorkspace.willSleepNotification`, the distributed
  `com.apple.screenIsLocked` notification, and idle time measured with
  `CGEventSource.secondsSinceLastEventType`. The idle timeout can be 5 min, 15 min (default), 30 min, 1 h or
  Off. `NSApplication.willTerminateNotification` also locks. Each trigger except quitting can be turned off in
  Settings.
- **What `UserDefaults` holds:** mount path and mount mode (`mountMode`: `folder` or `drive`), auto-lock settings, Touch ID preference, auto-mount, upload
  settings, and the locked mark. It holds no address, token, name, key or vault data. The server address and
  device name are kept by the helper inside its state directory.
- **Vault Browser state is memory only.** Folder listings, search results, pins, thumbnails (an in-memory
  cache of at most 600 images) and the selected file's preview (at most 8 MiB; text at most 256 KiB) live in
  `VaultBrowserViewModel`. Nothing is written to disk. On every transition to locked, setup or helper
  unavailable, `VaultViewModel.onScreenChange` wipes all of it synchronously, and replies that arrive after the
  wipe are dropped (a generation counter). Decrypted bytes reach the disk only through *Export Copy…*, to the
  path the user picked in an `NSSavePanel`.
- **Plain HTTP.** An `http://` server address is accepted only after a warning that the token and the traffic
  pattern are visible on that network unless a private tunnel such as Tailscale carries it.
- **Reset.** *Reset Local Vault* runs only after a confirmation dialog that names what will be removed. It
  calls `reset` and forgets the Touch ID session. `corrupt` never triggers a reset on its own.

- **Server address input.** Whitespace is trimmed and the scheme is lowercased before it is sent
  (`ServerAddress.normalize`), so an auto-capitalized `Http://` is accepted by the helper; the HTTP warning
  still appears for any letter case. The address and search fields disable autocorrection.

## Build

Requirements: Xcode 16 or later (tested with Swift 6.4), and Rust from rustup (`~/.cargo/bin/cargo`).

```sh
# Unit tests and a debug build of the app only
swift build --package-path macos/SsyncMacApp
swift test  --package-path macos/SsyncMacApp

# Full app bundle: helper (cargo --release) + app (swift -c release) -> macos/build/SsyncMac.app, ad-hoc signed
macos/scripts/build-app.sh            # options: --debug, --skip-daemon
open macos/build/SsyncMac.app
```

`build-app.sh` runs `cargo build --release --manifest-path macos/Cargo.toml` and
`swift build -c release --package-path macos/SsyncMacApp`. It then copies both binaries into
`Contents/MacOS/`, writes `Contents/Info.plist` (`CFBundleIdentifier=io.acaz.ssync.mac`, `LSUIElement=true` so
the app has no Dock icon, `NSFaceIDUsageDescription`, `CFBundleIconFile=AppIcon`), and signs with
`codesign --force --deep --sign -`. The icon is drawn by `macos/scripts/generate-icon.swift` (a squircle with a
sapphire-to-indigo gradient and a white shield with a lock), which writes the ten PNGs of an `.iconset`;
`iconutil -c icns` turns them into `Contents/Resources/AppIcon.icns`. To regenerate it by hand:

```sh
swift macos/scripts/generate-icon.swift /tmp/AppIcon.iconset
iconutil -c icns /tmp/AppIcon.iconset -o /tmp/AppIcon.icns
```

To run during development without a bundle:

```sh
$HOME/.cargo/bin/cargo build --manifest-path macos/Cargo.toml
SSYNC_MAC_DAEMON=$PWD/macos/target/debug/ssync-mac-daemon swift run --package-path macos/SsyncMacApp
```

## Use

1. **Setup.** Click the menu bar icon. Enter the server URL, the bearer token (paste it or choose
   *Load Token File…*) and a device name. *Test Connection* runs `probe_server` and selects *Join Existing
   Vault* or *Create New Vault*. Creating a vault shows the recovery key and vault ID once. Copy them, store
   them safely and confirm before continuing.
2. **Unlock.** Use the password, or switch to *Recovery Key*. Options: *Remember with Touch ID*,
   *Mount at ~/sSync*, *Open in Finder after unlocking*. Once a session is saved, the page shows a prominent
   *Unlock with Touch ID* button.
3. **Dashboard.** Shows the mount status, server head `seq`, sync status, pending uploads and a breakdown of
   local storage. Buttons: *Open in Finder*, *Upload…*, *Sync Now*, *Mount/Unmount*, *Lock Now* and
   *Lock & Require Password*. You can also drop files or folders on the upload zone. Uploads go to the upload
   folder (default `/`) through the same duplicate check as the browser (see *Uploads* below); a live
   progress bar shows files, bytes, speed and time left, and *Transfers…* opens the Transfers window.
   *Open Vault Browser* (⌘O) opens and focuses the main window; *Download Pins* starts or stops offline
   downloads.
4. **Settings** (gear icon). *Bandwidth* (upload and download limits), *Startup* (*Open sSync at Login*), mount point (`~/sSync` by default), *Mount as* (*Folder* (default) or *Network
   Drive*, with *Remount Now* while mounted), lock on sleep and on screen lock, idle timeout,
   Touch ID status and *Remember* toggle, *Vault Security* → *Change Password…* (while unlocked, see
   *Change Vault Password* below), *Change Server / Token…* (while unlocked), *Keep free* (minimum
   free space), *Clear Cache*, *Forget Local Vault…*.

### Vault Browser window

Open it from the menu bar (*Open Vault Browser*, or the window icon in the header) or by opening the app again
from Finder/Spotlight. It is a resizable window (1040 × 660 by default). While the vault is locked or not set
up, the window shows the same setup, unlock or "helper unavailable" page as the menu bar, so everything can be
done from the window.

Unlocked, it is a `NavigationSplitView`:

- **Sidebar:** *Files*, *Search*, *Offline Pins* (badge with the pin count), *Storage & Server*; footer with
  the mount state, server `seq`, *Sync Now* and *Lock*.
- **Files** (a Finder-style explorer): unified toolbar with *Back* / *Forward*, *View* (list/grid), *Sort*,
  *New Folder*, *Rename*, *Delete*, a Transfers gauge (`done/total` while uploading), *Upload…* and the
  Inspector toggle. Hover breadcrumbs (click any ancestor), list (`Table` with name, date modified, size
  right-aligned, kind) or grid with thumbnails, badges (*Pinned*, *Pinned by folder*, *On device*, *Partial*)
  and a status bar (item count, selection count and size, sync and mount state, *Load More*). Multi-select with
  ⌘-click and ⇧-click in both views; with 2+ items selected an action bar offers *Pin*/*Unpin*, *Delete…* and
  *Move to…*, *Export…* and *Deselect*. Item context menu: *Open*, *Quick Preview*, *Rename…*, *Move to…*,
  *Cut*, *Move N Items Here* / *Move N Into “folder”* (while items are cut), *Keep Offline (Pin)* / *Unpin*,
  *Export Copy…*, *Export to Folder…*, *Reveal in Mounted Folder*, *Delete “name”…*; on empty space: *New
  Folder…*, *Upload Files…*, *Move N Items Here*, *Clear Cut Items*, *Select All*, *Sync Now*. Deleting
  always asks first, naming what goes (`Delete “photo.jpg”` / `Delete 4 Items`). *New Folder* and *Rename*
  use a small sheet that checks the name (no `/`, not `.`/`..`, no clash with a sibling, ignoring case and
  Unicode normalization). Pages of 200 rows load as you scroll. The folder refreshes after every sync that
  changed something, after uploads and after each change.
- **Moving:** *Move to…* (⇧⌘M) opens a sheet that browses the vault's folders with breadcrumbs and refuses the
  folder being moved, anything inside it and the folder that already holds the items. *Cut* (⌘X) dims the
  items to 50 %; open another folder and *Move Items Here* (⌥⌘V) moves them (`move_nodes`). Items can also be
  dragged onto a folder row, grid cell or breadcrumb segment, which shows an accent ring while hovered; dragging
  a selected item drags the whole selection.
- **Quick Preview** (Space, double-click a file, or click the Inspector preview): a full-window viewer with
  ← / → for the previous / next file, zoom (⌘+ / ⌘- / ⌘0) for images, *Pin* and *Export Copy…*. Everything is
  decrypted into memory only, with no temp files: images with `NSImage(data:)` and PDFs with
  `PDFDocument(data:)` (up to 32 MiB), text up to 512 KiB, and audio and video streamed by `AVPlayer` from a
  private `ssync-mem://node/<id>.<ext>` URL whose `AVAssetResourceLoaderDelegate`
  (`InMemoryVaultResourceLoader`) answers every byte range with `read_file_range`. Locking closes the viewer
  and drops the decrypted data.
- **Exports:** *Export…* (⇧⌘E) asks for a local folder (*Export Here*) and queues one `export_nodes` job for
  the selection; folders are exported with their contents.
- **Uploads:** *Upload…*, ⇧⌘U, or drop files and folders on the window. The app first asks the helper
  (`check_upload_conflicts`) which files already exist in the target folder. Without duplicates the upload
  starts right away. Otherwise the *Duplicate Resolution* sheet lists each duplicate (local vs. existing size
  and date, *Likely identical* hint) with *Skip* / *Overwrite* / *Keep Both* per file or for all, and a
  summary of what will happen; *Cancel All* uploads nothing. Files then upload one at a time with
  `upload_file`. A strip above the list shows the current file, `done/total`, percent, speed and time left,
  with *Details…* and *Cancel*.
- **Transfers window** (⌥⌘T, 560 × 420): uploads and exports of the session in one queue, filtered by *All*,
  *Active*, *Uploads*, *Downloads* and *Issues*, each row with a direction badge, destination, status
  (*Queued*, *Uploading*, *Exporting*, *Done*, *Exported*, *Overwritten*, *Skipped*, *Cancelled*, *Failed*),
  progress, speed and time left; *Cancel* / *Retry* per row (a retry gets a new job id; exports cancel with
  `cancel_export`), *Pause* / *Resume* (the item in flight finishes, queued ones wait), *Cancel All* and
  *Clear Finished*. The list
  lives in memory only and is wiped on lock and reset.
- **Search:** searches file and folder names only (never contents), every word must match. Results show
  icon, size and date, with *Show in Folder*.
- **Offline Pins:** summary and progress bar, *Download Now* / *Stop*, and each pin with `X of Y files`, bytes
  and *Unpin*. Downloads run `pin_download_step` in 32 MiB steps. On `no_space` the app calls `evict_cache`
  (reserve deficit + 16 MiB) and tries once more; if that fails too, downloads stop and the app says so —
  the same policy as Android's `DownloadGuard`. Pinning something, and every sync that changed something,
  continues the downloads.
- **Storage & Server:** *Finder Mount* with the mount point (*Choose…* / *Default*), *Mount as* (*Folder* /
  *Network Drive*), the current mount state and *Mount* / *Unmount* / *Remount Now*; storage bar with Pinned, Cache, Thumbnails, Index and free space on this Mac;
  *Minimum free space to keep* (512 MB, 1 GB (default), 2 GB, 5 GB, 10 GB, Off), sent with `set_space_reserve`
  after every unlock and whenever it changes; *Clear Cache*; *Change Server / Rotate Token* (`update_connection`,
  with the HTTP warning; local files, pins and cache are kept); *On Server* (`server_stats`: server disk use,
  vault data and change log size, last integrity check, damaged blobs, server version, *Refresh*; newer servers
  add *Health* (Live / Degraded), waiting sync polls and operator counters: disk state, available disk vs.
  warning threshold, disk sample age, active uploads vs. limit, rate-limited and rejected requests, dropped
  audit events and whether scrub is enabled); *Server Checkpoint* (when `checkpoint` is offered: publish,
  first-sync trust); *Server Space Report* (when `gc` is set or `gc_sweep` is true: preview, declare after a
  confirmation, the full declaration breakdown — state, head, declared files, pages, digest, unused uploads and
  bytes, marked files, grace and expiry times, sweepable + reason; a pending declaration adds *Retry Pending
  Declaration* and *Forget on This Mac…* and disables declare); *Managed
  Sweep* (when `gc` is `"sweep"` or the local journal is non-empty: pending sweeps, *Load Sealed Manifest*,
  entry list with generation, state and length, total declared bytes, *Confirm Sweep…* behind an alert that
  spells out declared vs. physical bytes, *Cancel Sweep*, and the receipt; one confirmation in flight at a
  time);
  *Transfers* with upload and download limits (Unlimited, 5, 10, 25, 50 MB/s) and *Open sSync at Login*
  (`SMAppService`, only from the `.app` bundle); *Vault Security* with *Vault Password* →
  *Change Password…*; *Forget Local Vault…* behind a confirmation.
- **Change Vault Password** (sheet, from *Storage & Server*, menu bar *Settings* or *Vault → Change Vault
  Password…*): verify with *Current Password* or *Recovery Key* (segmented; for a forgotten password or a
  Touch ID unlock), then *New password* and *Confirm new password*. An inline hint flags a mismatch or a new
  password equal to the current one, and *Change Password* stays disabled until the fields are valid. Sends
  `change_password`; all fields are cleared on submit, *Cancel*, close and lock, and the sheet closes on
  success or when the vault locks. The recovery key stays the same; other devices accept the old password
  until their next sync.
- **Offline:** when *Sync Now* or `server_stats` cannot reach the server, the status bar and sidebar footer
  show an *Offline* badge with *Retry*; the next successful sync clears it.
- **Inspector** (right column for the selected item): image preview, monospaced text preview for text files
  up to 256 KiB, otherwise a metadata card (dimensions, duration, type, size, modified, taken, pin and local
  state), with *Pin/Unpin*, *Export Copy…*, *Reveal in Mounted Folder* (when mounted), *Rename…* and
  *Delete…*. With several items selected it shows a summary (files, folders, total size, pinned) with *Pin
  All* / *Unpin All* and *Delete…*. Toggle it with ⌥⌘I.

Keyboard shortcuts:

| Shortcut | Action |
|----------|--------|
| ⇧⌘U | Upload Files… |
| ⇧⌘N | New Folder… |
| ⌘⌫ | Delete selection (asks first) |
| Space | Quick Preview (Space or Esc closes it) |
| Return | Rename… |
| ⌘A | Select All |
| ⌘X | Cut |
| ⌥⌘V | Move Items Here |
| ⇧⌘M | Move to… |
| ⇧⌘E | Export… |
| ⌥⌘T | Show Transfers |
| ⌘[ / ⌘] | Back / Forward |
| ⌘↑ | Enclosing Folder |
| ⌘1 / ⌘2 | List / Grid |
| ⌥⌘I | Show/Hide Inspector |
| ⇧⌘R | Sync Now |
| ⌘F | Find… |
| ⌃⌘L | Lock Now |

- **Read-only token:** when `status.read_only` is true or the helper answers `forbidden`, the menu bar header
  shows a *Read-only* badge and the dashboard, Files and Storage panes show a banner. Upload (buttons, drops,
  menu), *New Folder*, *Rename*, *Move* / *Cut* / drag-move, *Delete*, *Change Password*, *Publish
  Checkpoint*, GC declare / retry and the managed sweep are disabled (and refused in the view model before
  anything is sent); browsing, search, preview, export, pins and sync keep working.

Decrypted names, selection, history, pending duplicates, cut items, Quick Preview content, server stats,
checkpoint / GC / managed sweep results, the read-only flag and transfers live in memory only. Lock, a `locked`
event, reset and the helper exiting wipe them; the app never logs file names or paths.

If `create vault` cannot confirm that the server stored the new vault (`unconfirmed: true`), the recovery key
page shows a warning banner with the vault ID and recovery key so they are kept before anything else.

Menu bar icon: `lock.shield` locked · `externaldrive.fill.badge.checkmark` unlocked and mounted ·
`arrow.triangle.2.circlepath` syncing or uploading.

Errors appear as a banner that says what happened and what to do. They queue in arrival order, and a later
error never replaces one that has not been dismissed.

## Tests

`swift test --package-path macos/SsyncMacApp` covers:

- **NDJSON codec:** exact request bytes for all 70 methods (including every `upload_file` variant and conflict policy) (including every sort key), `VaultNode`, `PinInfo`,
  `InitVaultResult` with `unconfirmed`, the optional `DaemonStatus` fields, URL scheme normalization and HTTP
  detection, decoding every result type, all 16 error codes (including `forbidden`) plus
  unknown codes, all 6 events with every upload phase (including `cancelled` and `file_name`) and `export_progress`, `read_file_range`, `export_nodes`, `server_stats` (string or number `protocol`), `set_transfer_limits`, the drag payload, move validation, the conflict
  check, upload, cancel, delete and move results, malformed lines, and line splitting across chunks.
- **`DaemonClient`** against a fake shell helper: `--state-dir`, overlapping requests matched by id, events,
  error replies, `lock` + `shutdown` at quit, a pending request failing when the helper is killed, and a
  missing executable.
- **`VaultViewModel`** with a mock transport and session store: setup, probe, create and join, input
  validation, unlocking with a password, a recovery key or Touch ID, cancel and Keychain failure, stale
  session keys, the locked mark refusing an item that could not be deleted, both revoke steps failing, lock
  failing and the helper restarting, auto-lock, sync, mount, the duplicate check and
  resolution sheet (defaults, kind mismatch forced to skip, *Cancel All*), per-file uploads with live progress,
  cancelling a queued or running file and *Cancel All*, retry with a new job id, *Clear Finished*, lock and reset
  wiping transfers and pending duplicates, upload failure, clear
  cache, reset and a failed reset, `change_password` (unlock required, local validation, current password
  and trimmed recovery key, `wrong_password`, the `cancelled` race with another device), events driving the screen, and the helper exiting;
  exports (job id, `export_progress`, `cancel_export`), *Pause* / *Resume*, server stats and the offline flag,
  transfer limits after unlock and on change (and an older helper without them), *Open at Login*, and lock
  wiping transfers, pause and server state.
- **Phase 2** (`Phase2Tests`): `configure_and_join` with `trust_checkpoint` (default off), `read_only` in
  `status` / `state_changed`, `forbidden`, `server_stats` with `ops` / `health_live` / `waiting_polls` (and an
  older server without them), `storage_features.gc`, the full `gc_declare_fresh` report and the snapshot-bound `gc_declare_discard_exact` line, `gc_capabilities` (fail-closed on legacy, spoofed, malformed or failing helpers),
  every managed sweep payload and outcome; in the view model: read-only from status, events and `forbidden`
  replies (and after a token change), writes refused without a request, sweep preview → confirm → receipt,
  `grace_pending` keeping the seal, the in-flight guard against a double confirm, cancel, an older helper
  without sweep routes, and lock, reset and a `locked` event wiping every checkpoint, GC, managed sweep, server
  stats and read-only state.
- **`VaultBrowserViewModel`** with a fake vault: listing, sort and paging, folder navigation, search and *Show
  in Folder*, thumbnails and previews, pin toggle, the `pin_download_step` loop with Stop, `no_space` →
  `evict_cache` → retry and the stop after a second `no_space`, `set_space_reserve` after unlock and on change,
  `update_connection` while unlocked, export, reveal, uploads into the open folder (by id), multi-select
  (toggle, range, totals), Back/Forward history, create folder, rename (including breadcrumbs), delete (including
  the open folder) and move, cut and *Move Items Here*, drops (including onto itself), folder listing for the
  Move sheet, ranged reads, *Select All*, name validation, mutation errors, refresh on `sync_update`,
  and that lock, a `locked` event, reset and the helper exiting wipe every node, search result, pin, thumbnail
  and preview at once (and late replies are dropped).
- **`KeychainSessionStore`** with a mock Keychain: biometry vs. user-presence flags, key validation, and
  independent erase and mark steps.
- **`AutoLockController`:** sleep, screen lock, idle (fires once per idle period, Off, only while unlocked),
  quit, stop, and notifications posted from a background thread.
