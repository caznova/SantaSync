# sSync Android ↔ macOS Feature Parity Specification

> **Status:** Authoritative parity specification for Mac handover of the Android client (`sSync-client/android`) once `studio` finishes the current w35 review/fix cycle and hands over `main`.
> **Goal:** `Feature(Android Client) == Feature(macOS Client)` — zero feature drift, shared Rust core/FFI logic, zero plaintext at rest on both platforms.
> **Date:** 2026-11-29

---

## 1. Architectural Principle (Shared Core, Thin Platform UI)

Both macOS (`SsyncMac.app` → `ssync-mac-daemon`) and Android (`android/app` → `libssync_android.so` via UniFFI `ssync-ffi`) share the exact same Rust crates:

| Layer | macOS | Android | Source of Truth |
|---|---|---|---|
| Cryptography, Key derivation, SQLCipher index, Blob cache, Preflight | `ssync-core`, `ssync-format`, `ssync-writer`, `ssync-net` | Identical crates via `ssync-ffi` + `android/native` | `crates/*` |
| Mutations (Upload, Rename, Delete, Move, Create Folder, Change Password) | `ssync-mac-daemon` | `ssync-ffi` (`VaultSession` / writer bindings) | Shared `crates/ssync-core` + `crates/ssync-writer` |
| Platform UI & OS integration | SwiftUI (macOS 15+), Touch ID Keychain, NFS mount | Jetpack Compose (Material 3, API 29+), Android Keystore BiometricPrompt, SAF, Media3, `FLAG_SECURE` | Platform UI layer only |

### Non-Negotiable Security Invariants (Both Platforms)
1. **Zero plaintext at rest:** All local metadata (`store.db`, `writer.db`) encrypted via SQLCipher 4 (`K_local = blake3::derive_key("sSync v1 local store key", MK)`). Blobs stored encrypted in private app storage (`noBackupFilesDir/vault-cache` on Android, `~/Library/Application Support/sSync/blobs` on Mac).
2. **Zero plaintext temp files for preview/playback:** Images, PDFs, Audio, and Video stream strictly from decrypted in-memory byte ranges (`Vault::read_file` / `FileReader`). On Android, Media3 uses a custom `DataSource` backed by `FileReader`; PDF uses `ParcelFileDescriptor` / in-memory buffer or encrypted stream without writing decrypted files to external/shared storage.
3. **Zero secret leakage:** Passwords, recovery keys, bearer tokens, and decrypted filenames never appear in logs, crash diagnostics, `toString()`/`description`, or unencrypted prefs. Android keeps `FLAG_SECURE` enabled across all vault screens (including Recents).
4. **Immediate memory wipe on lock:** Locking (manual, idle, background/screen-off) cancels active uploads/exports, clears in-memory view-model state, wipes thumbnails/previews/clipboard tokens, and drops `MasterKey` / `FileReader` handles.

---

## 2. Complete Feature Parity Matrix (Mac ↔ Android)

| # | Capability | macOS Client (`feat/macos-app`) | Android Client Target (`android/`) | Shared Rust Support |
|---|---|---|---|---|
| **1** | **Vault Setup & Join** | Create New Vault (one-time Recovery Key screen + copy + clipboard wipe) / Join Existing Vault / `probe_server` / HTTP warning | Identical flow in Compose; `FLAG_SECURE` on Recovery Key screen; copy with Android 13+ `EXTRA_IS_SENSITIVE` + auto-clear | `Vault::probe_server`, `Writer::create`, `Vault::configure` |
| **2** | **Unlock & Session Security** | Password, Recovery Key, Touch ID Keychain (`export_session_key`), Auto-Lock (sleep / screen lock / idle), Lock & Require Password | Password, Recovery Key, BiometricPrompt + Android Keystore AES-GCM wrapped session key (`setInvalidatedByBiometricEnrollment(true)`), Auto-Lock (background / screen off / idle), Lock & Require Password | `unlock_with_password`, `unlock_with_recovery_key`, `unlock_with_session_key`, `export_session_key` |
| **3** | **Change Vault Password** | Sheet with Current Password **or** Recovery Key → `change_password` → server re-wrap + immediate local header sync | Settings → Vault Security → Change Vault Password screen/sheet with Current Password **or** Recovery Key tabs; zeroize secrets on submit/cancel/lock | New `ssync-ffi` binding wrapping `ssync_writer::change_unlocked_password` + recovery-key re-wrap (same logic as `macos/daemon/src/rpc/password.rs`) |
| **4** | **File Explorer Browsing** | Sidebar (Files / Search / Offline Pins / Storage & Server), List & Grid view toggle, Sort (Name / Date / Size / Taken) + Asc/Desc, Breadcrumbs, Multi-select, Inspector details | Bottom nav / Drawer (Files / Search / Offline Pins / Storage & Settings), List & Grid toggle, Sort menu, horizontal Breadcrumb bar, Long-press multi-select action bar, Details bottom sheet | `list_children`, `get_node`, `ancestors`, `thumbnail` |
| **5** | **Folder & File CRUD** | New Folder, Rename (base-name pre-selection & sibling validation), Delete (single & multi with critical confirmation), **Move to…** folder picker + Cut/Paste | FAB/Menu New Folder dialog, Rename dialog (select base name before extension + `normalize_name` validation), Delete confirmation dialog (single & multi), **Move to…** folder tree picker bottom sheet/screen (blocks moving folder into itself/descendant) | New `ssync-ffi` mutation methods (`create_folder`, `rename_node`, `delete_nodes`, `move_nodes`) built on `Vault::node_source` + `Vault::is_descendant` + `Vault::lookup_exact_children` |
| **6** | **Multi-File & Folder Upload + Pre-Upload Duplicate Check** | Multi-select files/folders + Drag & Drop → `check_upload_conflicts` (client core preflight) → Duplicate Resolution dialog (Skip / Overwrite / Keep Both / Cancel All + Apply to All; `kind_mismatch` skip-only) → per-file upload | SAF `ACTION_OPEN_DOCUMENT` (multi-select) + `ACTION_OPEN_DOCUMENT_TREE` (folder) + Android Share Intent (`ACTION_SEND` / `ACTION_SEND_MULTIPLE`) → `check_upload_conflicts` → Compose Duplicate Resolution sheet (identical 4 policies + Apply to All) → foreground WorkManager / Service per-file upload | `ssync_core::preflight` (`check_upload_conflicts`) + new `ssync-ffi` `upload_file` with `conflict_policy` (`skip`\|`overwrite`\|`keep_both`) & cancel token |
| **7** | **Unified Transfers Screen (Uploads + Exports)** | `Transfers` window + inline progress strip: live per-file progress, bytes done/total, speed (MB/s), ETA, filters (All / Active / Uploads / Downloads / Issues), per-file Cancel / Retry, Cancel All, Clear Finished, **Pause / Resume** | `Transfers` screen + Android Foreground Service progress notification: live per-file progress, speed, ETA, filter chips (All / Active / Uploads / Downloads / Issues), per-file Cancel / Retry, Pause / Resume, Clear Finished | `upload_progress` & `export_progress` callbacks via UniFFI callback interface; pause/cancel state in Rust |
| **8** | **Full Media & Document Preview (Lightbox)** | Space / double-click Lightbox: full-res Image (zoom/pan + prev/next), Video (`AVPlayer` over `read_file_range`), Audio, PDF (`PDFView` from in-memory `Data`), Text | Full-screen Viewer pager (swipe prev/next across folder): Image (pinch-to-zoom, 64 MiB decoder budget), Video & Audio (Media3 `ExoPlayer` via custom `FileReader` `DataSource` with seeking), PDF (`PdfRenderer` via custom seekable `ParcelFileDescriptor` / in-memory stream), Text viewer | `Vault::read_file(id, offset, len)` / `FileReader` (already in `ssync-core`) |
| **9** | **Multi-File & Folder Export (Download)** | Single file (`NSSavePanel`) + Folder/Multi-select (`NSOpenPanel` → `export_nodes` + `cancel_export`) with live progress in Transfers | Single file (`ACTION_CREATE_DOCUMENT`) + Folder/Multi-select (`ACTION_OPEN_DOCUMENT_TREE` → recursive SAF DocumentFile export via Rust chunked reader) with live progress & Cancel in Transfers | `Vault::open_file` + chunked `read_next` + recursive `list_children` + cancel token |
| **10** | **Search** | Debounced name search (files & folders only), Show in Folder, context actions (Rename / Move / Pin / Export / Delete) | Search tab with debounced name search, Show in Folder, overflow/long-press actions (Rename / Move / Pin / Export / Delete) | `Vault::search` |
| **11** | **Offline Pins & Space Reserve** | Pin / Unpin files & folders, Download Pins Now / Stop, local storage breakdown bar (Pinned / Cache / Thumbnails / Index), Space Reserve picker, Clear Cache | Identical Offline Pins screen + Storage breakdown bar, Space Reserve picker, Clear Cache, Wi-Fi-only toggle for Pin auto-download | `set_pinned`, `list_pins`, `pin_download_step`, `set_space_reserve`, `evict_cache`, `clear_cache`, `storage_stats` |
| **12** | **Server Storage, Health & Offline Status** | `server_stats` (`GET /v1/stats`): server vault bytes, blob count, log head, optional server disk free/warning & last scrub; inline Offline/Reconnecting banner | `Storage & Settings` → "On Server" card showing server vault bytes, blob count, log head, optional server disk free/warning & last scrub; Offline/Reconnecting top banner with Retry | New `ssync-ffi` `server_stats()` wrapping `Remote::stats()` |
| **13** | **Transfer Throttling (Bandwidth Limit)** | `set_transfer_limits` (`max_upload_bps` / `max_download_bps`: Unlimited / 5 / 10 / 25 / 50 MB/s) enforced in daemon chunk loop | Same Bandwidth Limit setting in `Storage & Settings` (plus optional metered/cellular cap) enforced in shared Rust transfer pacer | Shared rate limiter in `crates/ssync-core` or `ssync-ffi` |
| **14** | **Live Connection Update & Forget Local Vault** | Update Server URL / Bearer Token / Device Name while unlocked (keeps local data); Forget Local Vault confirmation | Identical in `Settings → Server` and `Settings → Forget Local Vault` | `Vault::configure`, `Vault::reset` |

---

## 3. Shared Rust FFI Additions Required for Android (`crates/ssync-ffi`)

To keep Android thin and 100% consistent with macOS (zero duplicated crypto, preflight, or record-building logic in Kotlin), add the following UniFFI-exported APIs to `crates/ssync-ffi` (reusing `ssync-core` & `ssync-writer`):

### 3.1 Mutations & Security
```rust
// Mirroring macos/daemon/src/rpc/explorer.rs & password.rs
pub enum FfiPasswordChangeAuth {
    CurrentPassword { current_password: String },
    RecoveryKey { recovery_key: String },
}

pub enum FfiConflictPolicy {
    Skip,
    Overwrite,
    KeepBoth,
}

impl VaultHandle {
    pub fn create_folder(&self, parent_id: String, name: String) -> Result<FfiNode, FfiError>;
    pub fn rename_node(&self, id: String, new_name: String) -> Result<FfiNode, FfiError>;
    pub fn delete_nodes(&self, ids: Vec<String>) -> Result<FfiMutationSummary, FfiError>;
    pub fn move_nodes(&self, ids: Vec<String>, target_parent_id: String) -> Result<FfiMutationSummary, FfiError>;
    pub fn change_password(&self, auth: FfiPasswordChangeAuth, new_password: String) -> Result<(), FfiError>;
}
```
- **Contract rules:**
  - `change_password` zeroizes all secrets (`Zeroizing<String>`), authenticates via `ssync_writer::change_unlocked_password` (for current password) or `VaultHeader::reset_password` + `replace_vault` with readback reconciliation (for recovery key), then runs `sync_now()` (falling back to atomic `header` write) so immediate re-lock uses the new password.
  - `move_nodes` rejects cycles via `Vault::is_descendant(id, target_parent_id)` and rejects sibling collisions via `Vault::lookup_exact_children`.
  - `rename_node` / `create_folder` normalize names via `ssync_format::normalize_name` and reject exact sibling collisions.

### 3.2 Pre-Upload Conflict Check & Interruptible Per-File Upload
```rust
pub struct FfiLocalUploadCandidate {
    pub local_id: String,        // Android SAF URI or local path handle
    pub relative_path: String,   // e.g. "Trips/photo.jpg"
    pub size: u64,
    pub mtime_ms: i64,
    pub is_dir: bool,
}

pub struct FfiUploadConflict {
    pub local_id: String,
    pub relative_path: String,
    pub local_size: u64,
    pub local_mtime_ms: i64,
    pub conflict_kind: String,   // "same_name" | "kind_mismatch"
    pub likely_identical: bool,
    pub existing: FfiNode,
}

pub trait FfiTransferProgress: Send + Sync {
    fn on_progress(&self, phase: String, bytes_done: u64, bytes_total: u64);
}

pub trait FfiCancelToken: Send + Sync {
    fn is_cancelled(&self) -> bool;
}

impl VaultHandle {
    pub fn check_upload_conflicts(
        &self,
        parent_id: String,
        candidates: Vec<FfiLocalUploadCandidate>,
        sync_first: bool,
    ) -> Result<Vec<FfiUploadConflict>, FfiError>;

    pub fn upload_stream(
        &self,
        parent_id: String,
        relative_path: String,
        size: u64,
        mtime_ms: i64,
        policy: FfiConflictPolicy,
        source: Box<dyn FfiByteSource>,   // wraps Android ContentResolver InputStream!
        thumb_jpeg: Option<Vec<u8>>,      // generated in Kotlin/Android Bitmap/MediaMetadataRetriever
        cancel: Box<dyn FfiCancelToken>,
        progress: Box<dyn FfiTransferProgress>,
    ) -> Result<FfiUploadOutcome, FfiError>;
}
```
- **Why `FfiByteSource` instead of file paths on Android:** Android SAF (`content://`) URIs cannot be opened directly with POSIX paths from Rust; passing a chunked `FfiByteSource` trait backed by `ContentResolver.openInputStream(uri)` avoids copying multi-GB files into app storage before encryption!

### 3.3 Server Stats, Streaming Preview & Transfer Throttling
```rust
pub struct FfiServerStats {
    pub protocol: u32,
    pub server_version: String,
    pub vault_initialized: bool,
    pub blob_count: u64,
    pub blob_bytes: u64,
    pub log_head: u64,
    pub log_bytes: u64,
    pub disk_free_bytes: Option<u64>,
    pub disk_total_bytes: Option<u64>,
    pub disk_warning: Option<bool>,
    pub last_scrub_ms: Option<i64>,
    pub scrub_corrupt_count: Option<u64>,
}

impl VaultHandle {
    pub fn server_stats(&self) -> Result<FfiServerStats, FfiError>;
    pub fn read_file_range(&self, id: String, offset: u64, length: u32) -> Result<Vec<u8>, FfiError>;
    pub fn set_transfer_limits(&self, max_upload_bps: u64, max_download_bps: u64);
}
```

---

## 4. Android UI / UX Screen Mapping (Jetpack Compose + Material 3)

1. **Files Screen (`FilesScreen`)**
   - Top bar: Folder title, Back/Up breadcrumb strip (compact single-row horizontal scroll), View toggle (List/Grid), Sort menu, Transfers badge (circular progress ring when active), Overflow (`New Folder`, `Upload Files`, `Upload Folder`, `Sync Now`).
   - Long-press multi-select contextual top bar: count + total bytes, `Move`, `Pin/Unpin`, `Export`, `Delete`.
   - Item overflow / swipe actions: `Preview`, `Details`, `Rename`, `Move to…`, `Keep Offline (Pin)`, `Export`, `Delete`.
2. **Duplicate Resolution Bottom Sheet / Dialog (`UploadConflictDialog`)**
   - Identical semantics to macOS `UploadConflictSheet`: lists each conflict with local vs vault size/date + `"Likely identical"` badge (`kind_mismatch` locked to `Skip`), per-item chips (`Skip` / `Overwrite` / `Keep Both`), bulk row (`Skip All` / `Overwrite All` / `Keep All`), primary CTA (`Continue Upload`) and `Cancel All`.
3. **Move Picker Sheet (`MoveNodesSheet`)**
   - Folder browser starting at `Vault` root with breadcrumb navigation, disables moving into self/descendants or current parent, primary CTA (`Move Here`).
4. **Media & Document Lightbox (`MediaViewerScreen`)**
   - HorizontalPager over viewable files in the current folder; respects Android viewer memory ceiling (64 MiB image budget from `android/README.md`), Media3 `ExoPlayer` for video/audio with seek bar, `PdfRenderer` for PDFs, scrollable monospaced view for text, top bar actions (`Pin`, `Export`, `Details`).
5. **Transfers Screen (`TransfersScreen`) + Foreground Notification**
   - Unified Uploads & Exports/Downloads list with overall progress bar, speed, ETA, filter chips (`All`, `Active`, `Uploads`, `Downloads`, `Issues`), `Pause / Resume`, `Cancel All`, `Clear Finished`, per-row `Cancel` / `Retry`.
   - Active uploads/exports run in an Android Foreground Service (`DATA_SYNC`) so transfers continue reliably when the app moves to the background (while pausing/cancelling cleanly if Auto-Lock triggers).
6. **Storage & Settings Screen (`StorageSettingsScreen`)**
   - **On Server** card (`server_stats`: total vault size, blob count, head seq, disk free/warning badge when server provides it).
   - **On This Device** card (Pinned / Cache / Thumbnails / Index segmented bar, Space Reserve picker, Clear Cache).
   - **Transfers** card (Bandwidth Limit picker: Unlimited / 5 / 10 / 25 / 50 MB/s; Wi-Fi only for offline pins).
   - **Vault Security** card (Biometric unlock toggle, Auto-Lock timeout, **Change Vault Password…** opening `ChangePasswordScreen` with Current Password / Recovery Key tabs).
   - **Server** card (Server URL, Change Server / Token) + **Forget Local Vault**.

---

## 5. Phase 2 Shared Parity (Synced with `studio` Server Wave)

This section describes what both platforms actually ship with the `p2/server4` storage wave. It replaces the
earlier draft that promised a v1 `gc/sweep` with a 30-day grace period: that flow is **permanently excluded**.
Sweep is a dormant server mode; no client of this code base may ever drive it, on any platform. The storage
roadmap's v1 exclusion is a product invariant, not a missing feature.

1. **Server maintenance: plan-only GC declaration (never a sweep):**
   - The server advertises `GET /v1/storage/features` → `{checkpoint, max_checkpoint_bytes, gc:"plan"|"sweep"}`.
     On a plain v1 server the whole maintenance UI is hidden on both platforms.
   - Core helpers: `Vault::gc_live_preview()` (local-only count of blobs the current log references) and
     `Vault::gc_declare()` (two-phase v2 plan: `POST /v2/gc/plans` → `PUT /v2/gc/plans/{id}/marks` pages →
     `POST /v2/gc/plans/{id}/seal`, returning a signed candidate report). The declaration is frozen first
     inside an encrypted SQLCipher journal next to the store: the sorted live-id rows, the head, the vault
     binding and the request id commit before anything is sent, so a lost reply or a restart resumes the
     exact same plan, pages and digest instead of declaring a second, different set. A frozen declaration
     whose head or vault binding no longer matches the unlocked vault fails closed; `Vault::gc_declare_discard()`
     forgets it locally (nothing is sent).
   - UI: Android `Storage → Server Maintenance` card (`StorageScreen.kt`) and macOS
     `Storage & Server → Server Maintenance` section (`StoragePane.swift`). The declaration always runs
     behind an explicit consent dialog that says what will be recorded and that nothing is deleted and no
     space is reclaimed. A `sweep`-mode server is described ("this app cannot command sweeps") but never
     driven. The candidate report is display-only.
2. **Encrypted checkpoint publication and opt-in first-sync trust:**
   - Core: `Vault::publish_checkpoint()` replays the exact authenticated log prefix into a private reducer,
     refuses to publish unless the local catalog is that verified state at the verified head, and CASes the
     publication into `PUT /v1/checkpoint` (lost replies are resolved by exact GET comparison, never retried
     blind).
   - A fresh device consults the checkpoint only after the operator turns on **first-sync trust** for the
     session (`set_checkpoint_trust`, Android switch in the maintenance card, macOS toggle in Server
     Maintenance). A shared bearer alone is never treated as a publisher to trust; without consent the slot
     is not even read and the whole log is replayed from zero. With consent, the hint is bound to the
     served history by recomputing the prefix digest through the sealed sequence, and install plus the
     entire tail replay run in a private catalog that is discarded atomically unless it validates end to
     end (`docs/FORMAT.md` §7).
   - Trust is session-scoped: locking the vault resets it on both platforms. It is never persisted.
3. **Shared Soft-Delete / Trash Convention (Optional Coordinated Wave — not implemented):**
   - If adopted on both clients, agree on a single core representation (e.g. reserved root-level hidden
     Trash folder or `trashed_at_ms` metadata op in `ssync-format`) so deleted items on Mac can be restored
     on Android and vice versa. Deletion today is immediate and permanent on both platforms; this feature
     is optional coordination work, and its absence is never a reason to permit server-side deletion.

---

## 6. Verification & Release Gates for Android Implementation

When implementing this spec on Android:
1. **Rust gates:** `$HOME/.cargo/bin/cargo clippy --workspace --all-targets -- -D warnings` (0 warnings) + `$HOME/.cargo/bin/cargo test --workspace` (100% pass, including preflight, CRUD, `change_password`, `read_file_range`, `server_stats`, throttling, checkpoint publication/bootstrap trust and GC declaration).
2. **Android JVM & binding gates:** `./scripts/build-android-libs.sh` + `./gradlew :app:testDebugUnitTest :app:bindingIntegrationTest :app:lintDebug`.
3. **Device / Emulator gates:** `scripts/device-test.sh` against a SHA-pinned APK/native-lib build and a real `p2/server4` (storage extensions on) on a dedicated disposable `ssync-api36` AVD, covering setup/unlock, folder CRUD + move, multi-file upload with duplicate dialog, media viewer, folder export, change password, lock wipe, `FLAG_SECURE` verification (zero plaintext on device storage), and the maintenance flows: checkpoint publish, bootstrap refusal without consent, bootstrap with consent plus full-replay fallback, and the consent-gated GC declaration. Evidence (binary hashes, full exit results, wire tap, scanner output) is retained per run.
4. **macOS parity evidence:** the same maintenance flows are exercised by the SsyncMacApp test suite (`swift test` in `macos/SsyncMacApp`) with the daemon RPC; the daemon is the macOS maintenance surface.
