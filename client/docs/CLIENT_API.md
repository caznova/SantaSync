# sSync client API, version 1

Two surfaces are fixed here so the Rust core, the command line tool and the Android app can be built at the same
time: the **core API** that `ssync-ffi` exposes to Kotlin through UniFFI, and the **command line** of `ssync`.

## 1. Rules

- Every call is blocking and thread safe. The app calls from `Dispatchers.IO`; nothing here is `async`.
- The core does nothing between calls: it has no background thread or timer of its own. (A library may use a
  short-lived helper thread inside a call, for example for a name lookup with a timeout.) The caller decides
  when to sync and when to download.
- Node ids cross the boundary as 32 lowercase hex characters. The root folder is `"00000000000000000000000000000000"`.
- All sizes are bytes, all times are Unix milliseconds.
- Only **visible** nodes (`FORMAT.md` §5.2) are returned.
- No call keeps other calls waiting while it waits for the network. During a sync or a download, browsing,
  search, reads of data that is already local, and `lock()` return without waiting for the server.
- The same holds for local work that grows with the vault: applying a log page, counting storage, looking
  through the blob directory, working out what the pins still need. Browsing, search, `get_node`, reads of
  local data and `lock()` do not wait for it; while a page is being applied they answer from the state before
  that page. They do not wait for each other either: a search or a listing that has to look at many rows
  does not hold up `get_node`, a read or `lock()`. A read that starts after another read has returned never
  sees an older state of the index than that read saw (a pin it listed is still counted by `pin_count`).
  `lock()` does not move the database's write-ahead log into the database or do any other work that grows
  with the vault; that work is left for the next unlock or done outside `lock()`.
- While a vault stays unlocked, `store.db-wal` stays bounded whatever writes it (settings included) once no
  reader holds a snapshot in it: being admitted to a query is not holding a snapshot.
- `lock()` returns, for every caller, only when the database is closed and the keys are erased, also when
  another `lock()` is already under way.
- `storage_stats`, `list_pins`, `pin_count` and the bookkeeping of `pin_download_step` cost time in proportion
  to what changed since the previous call, not to the number of blobs stored or files pinned. The first call
  after `unlock_*` may look through the blob directory once, and so may the first call after something other
  than the core changed `cache_dir` (which the next rule does not allow, but a cleaner or a backup restore
  can do).
- A call whose target changed while it waited for the network (new server settings, a new version of the file,
  a changed set of pins, also when a sync removed a pinned folder or file) returns `Cancelled`; the caller calls again. Nothing that arrives for the old target is
  used after the change. What the call had finished before the change stays, exactly as after a network error:
  log pages already applied, and complete, authenticated blobs already stored. A `FileReader` and an
  `export_file` are never cancelled this way, because they are fixed to one version.
- Nobody else moves, replaces or writes in `data_dir`, `cache_dir` or the directory of an `export_file`
  destination while a call runs; the core does not defend plaintext against a process that can. It still
  refuses what it can see cheaply: `reset`, `clear_cache` and `evict_cache` fail with `Io` when a directory is
  no longer the one that was opened (compared by device and inode); a failed export removes the file it
  created and no other file that has taken its name; an export whose destination no longer names the file
  it wrote, or now lies inside `data_dir` or `cache_dir`, fails and removes what it wrote. The lock files
  are never deleted, and a process that only inherited a vault's lock (a child after `fork`) never releases
  it for the process that took it. Below `data_dir` and `cache_dir` the core never follows a symbolic
  link: it opens, creates and removes blob files only through directories it has checked to be real
  directories under the opened root, and an entry that is a link is `Io`. An `export_file` destination whose
  path passes through `data_dir` or `cache_dir`, whichever links lie on the way, is refused before anything
  is written.
- The original phone API was read-only. The Phase 1 writer additions below use the same v1 wire format.
  Pins, transfer limits and device settings remain local; they are not synced.

## 2. Types

```text
enum VaultState   { NotConfigured, Locked, Unlocked }
enum NodeKind     { Dir, File }
enum SortKey      { Name, Mtime, Size, TakenAt }
enum PinState     { None, Pinned, Inherited }        // Inherited = an ancestor is pinned
enum LocalState   { None, Partial, Full }            // how much of the content is on this device

record Node {
  id: String, parent_id: String,
  name: String,            // stored name
  display_name: String,    // name with the " (2)" suffix applied when siblings collide
  kind: NodeKind,
  size: u64,               // files: content size; folders: 0
  mtime_ms: i64,
  mime: String,            // "" when unknown
  width: u32, height: u32, duration_ms: u64, taken_at_ms: i64,
  has_thumb: bool,
  pin: PinState,
  local: LocalState,       // folders: always None in listings (use folder_stats)
}

record ServerInfo   { protocol: u32, server_version: String, vault_initialized: bool,
                      blob_count: u64, blob_bytes: u64, log_head: u64, log_bytes: u64 }
record SyncResult   { head_seq: u64, applied_records: u64, rejected_records: u64, changed: bool }
record FolderStats  { file_count: u64, dir_count: u64, total_bytes: u64, local_bytes: u64 }
record PinInfo      { node: Node, file_count: u64, total_bytes: u64, local_file_count: u64, local_bytes: u64 }
record PinProgress  { downloaded_bytes: u64,      // response-body bytes received by this call (batch frames and
                                                  // missing/rejected bodies included); network accounting only
                      stored_bytes: u64,          // ciphertext this call authenticated and newly stored; 0 = no local progress
                      remaining_bytes: u64, remaining_files: u64,
                      failed_files: u64,          // files this call could not fetch, see pin_download_step
                      done: bool }                // nothing remains, failed files included
record StorageStats { pinned_bytes: u64,          // blobs referenced by a pinned file
                      cache_bytes: u64,           // all other content blobs
                      thumb_bytes: u64, index_bytes: u64 }

error SsyncError {
  NotConfigured, Locked, WrongPassword,
  Network(message), Unauthorized, Protocol(message),
  NotFound, InvalidArgument(message),
  Corrupt(message),        // hash or authentication failure
  NoSpace, Io(message), Cancelled, AlreadyInitialized, Conflict(message)
}
```

## 3. `Vault` object

```text
Vault.open(data_dir: String, cache_dir: String) -> Vault
    // data_dir: index database and settings (must survive "clear cache")
    // cache_dir: blob store for content and thumbnails. Opening never touches the network.

state() -> VaultState
probe_server(url: String, token: String) -> ServerInfo            // no state change
configure(url: String, token: String, device_name: String)        // stores settings, fetches the vault header
    // url is `http://` or `https://`, a host, an optional port from 1 to 65535 and an optional path prefix;
    // anything else (user name, query, fragment, an empty host, a port out of range) is InvalidArgument and
    // nothing is sent. A numeric IPv4 host is four decimal numbers; a path prefix has no empty, `.` or
    // `..` segment, no percent escape and only characters
    // RFC 3986 allows in a path segment (a template such as `{tenant}` is InvalidArgument). The address is stored and shown in the form requests use.
unlock_with_password(password: String)
unlock_with_recovery_key(recovery_key: String)
export_session_key() -> bytes        // 32 bytes; the app wraps it with the Android Keystore
unlock_with_session_key(key: bytes)
lock()                               // forgets keys in memory
reset()                              // forgets configuration, index and all local blobs

sync_now() -> SyncResult             // refreshes the vault header (§4), then pulls and applies new log records
    // Log pages are applied as they arrive, each in one transaction together with the cursor. Other calls run
    // between pages, and a sync that stops early (an error, Cancelled, the end of the process) continues from
    // the last applied page. The first sync of a large vault therefore never starts over.
    // applied_records, rejected_records and changed cover everything applied since the last sync_now that
    // returned a result, so the pages of a sync that stopped early are reported by the next one that succeeds
    // (the counts are kept in store.db; a process that dies between the return of this call and its
    // caller reading the result loses that one notification, never data, so a caller refreshes what it
    // shows after every start). A server that reports a lower head than it did earlier in the same
    // sync is a Protocol error; pages already applied stay.
wait_for_changes(timeout_s: u32) -> bool   // long poll; true when the server head is ahead of the local index

list_children(parent_id: String, sort: SortKey, descending: bool, offset: u32, limit: u32) -> [Node]
    // folders first, then files; within each group by the sort key, ties by display_name
child_count(parent_id: String) -> u64
get_node(id: String) -> Node
ancestors(id: String) -> [Node]      // from the first folder under the root down to the node's parent
folder_stats(id: String) -> FolderStats
search(query: String, offset: u32, limit: u32) -> [Node]
    // names of files and folders only. Case-insensitive substring match on the NFC name; whitespace in the
    // query separates terms and every term must match. Never searches file contents. Works for Thai.

thumbnail(id: String) -> bytes?      // JPEG; null when the file has none. Fetched when first asked for, then
                                     // kept until the cache is cleared or evicted.
read_file(id: String, offset: u64, len: u32) -> bytes
    // random access; fetches only the chunks covering the range and keeps them. Returns fewer bytes at EOF.
    // len is at most 16 MiB (InvalidArgument above that).
open_file(id: String) -> FileReader
    // a reader fixed to the file version that is current at this call. A later sync that replaces or removes
    // the file does not change what the reader returns. After lock() every call on it returns Locked.
FileReader.size() -> u64
FileReader.read(offset: u64, len: u32) -> bytes     // like read_file, for playback and seeking
FileReader.read_next(len: u32) -> bytes
    // sequential: the first call starts at byte 0, each call continues where the last one stopped, and the
    // result is empty at the end. The plaintext is hashed on the way; the call that would deliver the last
    // bytes returns Corrupt instead when the whole file does not match content_hash. Whoever needs a whole
    // file (sharing, a full-size image) reads it this way, never by joining read_file ranges.
export_file(id: String, dest_path: String)   // whole file, verified against content_hash
    // Like a FileReader, it writes the version that is current at the call. It creates dest_path itself: an
    // existing file there is InvalidArgument, and so is any destination inside data_dir or cache_dir. Plaintext is written to dest_path and nowhere else. When the call fails the file is
    // removed; after a process death a partial file can remain there, so a caller that needs the file to
    // appear only when complete exports to a private name and renames it.

set_space_reserve(bytes: u64)        // not stored; 0 until the caller sets it, after each unlock
    // A download that would leave the filesystem of cache_dir with less free space than this is not started,
    // and the call returns NoSpace. Downloads in flight in other calls are counted, so two calls cannot spend
    // the same free bytes. Data that is already local is never refused, whatever the free space: when
    // bookkeeping for a local read (last use, a completed verification) cannot be written, the read
    // still returns the verified bytes. A blob whose size the index does not record counts as 1 MiB. The core
    // evicts nothing by itself.

set_pinned(id: String, pinned: bool)         // file or folder; a pinned folder covers everything under it,
                                             // including files that appear later
    // A pin whose node is no longer visible (removed on another device) protects nothing: its blobs count as
    // cache and can be cleared. It takes effect again if the node comes back. Unpinning accepts any pinned id.
list_pins(offset: u32, limit: u32) -> [PinInfo]   // by display_name, ties by id; limit is at most 1000
    // Pages are separate reads, not one snapshot: when pins change between two pages a row can be missed
    // or seen twice; a caller that needs the whole list reads it again when pin_count changed.
pin_count() -> u64
pin_download_step(max_bytes: u64) -> PinProgress
    // downloads missing blobs of pinned files, stopping after about max_bytes. Safe to interrupt at any
    // point: complete blobs are kept, so the next call continues where this one stopped. max_bytes counts
    // every byte received, also for a file that then fails.
    // A local blob that turns out to be cut short or fails authentication when it is read, here or in any
    // other call, is removed and counts as not downloaded: it is fetched again when the server can be
    // reached, and its file is no longer counted as local.
    // A file that cannot be fetched for a reason of its own (a blob missing or damaged on the server, a
    // content hash that does not match) is counted in failed_files and skipped; the other files still
    // download, and the failed one is tried again by a later call. Network, Unauthorized, NoSpace and Io stop
    // the call with that error.

storage_stats() -> StorageStats
clear_cache() -> u64                 // deletes content blobs and thumbnails of files no pin covers; returns bytes freed
evict_cache(bytes_to_free: u64) -> u64
    // deletes least recently used unpinned content blobs until bytes_to_free is reached (a read that
    // completed counts as a use, also when the vault is locked right after it), and after those the
    // least recently used thumbnails of unpinned files. Never touches content or thumbnails of pinned files.
    // Returns bytes actually freed, which may be less. A blob file that has another name (a hard link
    // somewhere else) frees nothing when its cache name is removed and is not counted. Bytes the call frees
    // while it reconciles the cache with its records (a damaged or partial file it removes) count toward
    // the target and the result. Use order is the order of completed reads; reconciling a blob found on disk
    // without a record gives it the time of its last read, never a newer one.
```

Storage policy, implemented by the caller with these calls: there is **no size limit** on pinned data or on the
cache. The app calls `evict_cache` only when free space on the device falls below a user setting; if that is not
enough it stops downloading and tells the user. Pinned data is never removed automatically.

### 3.1 Phase 1 writer additions

```text
create_vault(url, token, device_name, password) -> recovery_key_text
change_password(auth: CurrentPassword { old } | RecoveryKey { key }, new_password)
rotate_recovery_key(auth: CurrentPassword { old } | RecoveryKey { key }) -> recovery_key_text
server_stats() -> ServerInfo
lookup_exact_children(parent_id, name) -> [Node]
resolve_dir_path(absolute_path) -> String?
is_descendant(ancestor_id, candidate_id) -> bool     // inclusive
node_source(id) -> NodeSource                       // authenticated FileInfo; binding omits FK
check_upload_conflicts(parent_id, [UploadCandidate]) -> [UploadConflict]
create_folder(parent_id, name) -> Node
rename_node(id, new_name) -> Node
move_nodes(ids, dest_parent_id) -> [Node]
delete_nodes(ids) -> u64
upload_stream(req: UploadRequest, source: ByteSource, progress: TransferProgress, cancel: CancelToken) -> UploadResult
read_file_range(id, offset, len) -> bytes           // alias of read_file
set_transfer_limits(max_upload_bps, max_download_bps) // bytes per second; 0 = unlimited
```

- `create_vault` requires `NotConfigured` and an empty remote. It creates the header conditionally, opens the encrypted store and returns the recovery key for one-time display. Never log or persist this return value. Other writer calls require `Unlocked`. Password change authenticates the **current remote** header, replaces its exact ETag and publishes the acknowledged header locally before returning.
- Preflight operates on a single local snapshot. Pass relative paths (including directory segments), kind, size, mtime and optionally the 32-byte BLAKE3 content digest. Returned indices refer to the original candidate array. An intervening file is a kind mismatch. A file digest takes precedence over the size/mtime heuristic. Folder traversal uses NFC stored names, not display suffixes.
- Mutations authenticate the remote, plan against the current cursor and append conditionally. A changed head means fresh validation, not blind replay. An uncertain append is retried with identical bytes and record ID. Bulk mutations use one record when possible; if the selection exceeds the v1 count/size limits, earlier acknowledged batches survive a later failure. Internal refreshes do not consume the next public `sync_now` change notification.
- `rename_node`, `move_nodes` and a folder sync's rename re-publish the node's authenticated entry unchanged under the new name or parent (`FORMAT.md` §5.2 rule 1, §5.4): format version, file key, key slots and chunk map are the source record's bytes, so every chunk opens as before and a legacy entry (version 0 or 1) is never relabelled v2. A record that carries a v2 entry is sealed by the v2 writer, which needs the server's `blob_16m_framed`; the call probes `stats` once for such a selection and never for a legacy-only one. A v2 entry the v2 writer may not publish against this server (16 MiB chunks without `blob_16m_framed`) fails with `InvalidArgument`, a failed probe with its network error; either way nothing is appended, the node keeps its name and parent, and the writer counter is not consumed. A move record that carries a v2 entry uses the v2 plaintext budget; a legacy-only record keeps the v1 budget, so large legacy selections split as before.
- `UploadRequest` identifies one file by **parent node ID and leaf name**, not a local path. It carries size, mtime, MIME, dimensions, duration, capture time, optional thumbnail bytes and policy. `ByteSource.len()`/`read(offset, len)` access an immutable source during the blocking call; a nonempty short read is allowed. Progress reports plaintext bytes acknowledged/total. `CancelToken.cancel()` is safe on another thread or in a callback. Cancellation before append can leave unreferenced encrypted blobs, never a partially committed file. An append already dispatched cannot be undone.
- A same-name file may be skipped, overwritten (same node ID, new file key), or kept under a unique `stem (n).ext`; a directory/file mismatch is skip-only. Thumbnails are optional bounded JPEGs. Do not copy input to a temporary file. Blob traffic, not local range reads, uses the shared per-direction transfer budgets. Limits are in memory, not SQL or plaintext settings.

## 4. Local layout

Everything a client keeps on a device is locked by the vault keys. Someone who opens `data_dir`, `cache_dir` or
the command line tool's state directory in a file manager, or copies them to another machine, MUST learn no file
content, file or folder name, folder structure, time, thumbnail, key, server address or token. They learn only
how many files are there and how large they are.

| path | content |
|---|---|
| `data_dir/header` | the vault header in canonical form (`FORMAT.md` §3: wrapped keys only) |
| `data_dir/store.db` and its SQLite side files | encrypted database: settings (server address, token, device name), cursor, index, name search, pins, blob catalogue |
| `data_dir/.ssync-vault.lock`, `cache_dir/.ssync-vault.lock` | empty lock files |
| other names starting with `.ssync-` in the two directories | a write in progress (encrypted data, or the header); leftovers are removed at the next open |
| `cache_dir/blobs/aa/<id>` | blobs exactly as downloaded (still encrypted, `FORMAT.md` §4); decrypted on every read |

Rules:

- `store.db` is a SQLCipher 4 database with its default cipher settings (AES-256-CBC and HMAC-SHA512 per page)
  except `cipher_page_size = 16384`, which is set on every open (a quarter of the pages to encrypt during the
  first sync of a large vault). It is keyed with `K_local` (`FORMAT.md` §2) as a raw 32-byte key, so no password stretching happens here. Every page
  is encrypted and authenticated, including the pages in the write-ahead log and any rollback journal. SQLite
  temporary storage is memory only. A database that fails authentication is reported as `Corrupt`; it is never
  silently recreated.
- Unlocking with the password or the recovery key proves the key through the header, so a `store.db` that then
  fails to open is `Corrupt`. A session key cannot be checked against the header: when `store.db` does not open
  with it, `unlock_with_session_key` returns `WrongPassword` and the caller asks for the password.
- The core creates no other file, and none outside these two directories (it does not use the system temporary
  directory). It never writes anything derived from vault plaintext to disk, except the
  destination the caller names in `export_file`. Log lines and error messages never contain names, keys, the
  password or the token.
- `header` and blob files are written atomically (temporary file, then rename).
- An installation that writes reserves its device ID and counter lazily in `writer_identity` inside encrypted `store.db`. The v5 store version and required tables do not change; there is no Android `writer.db` or identity file. The next counter exceeds both the local reservation and the highest authenticated counter for that device in the log.
- The vault is configured when both `header` and `store.db` exist. On a vault that is not configured,
  `configure` first removes a leftover `header` or `store.db`, keeps its settings in memory, and `state()` then
  returns `Locked`; the first successful unlock in the same process creates `store.db` with those settings and
  then writes `header`, in that order. A process that ends before that leaves the vault `NotConfigured`. On a
  configured vault, `configure` replaces the settings and requires `Unlocked`.
- While locked, only `state`, `probe_server`, `configure`, the `unlock_*` calls and `reset` work; every other call
  returns `Locked`, before it looks at anything else (directories, files, the network): a locked vault whose
  directories were changed or replaced still answers `Locked`. `lock()` closes the database and erases the keys from memory. `lock()` on a vault that is
  already locked returns `Ok` (it is how the app closes a session in every state), and like every `lock()` it
  returns only after all work of earlier sessions and earlier `configure` calls has stopped touching the
  directories: nothing a call started before `lock()` returned writes, removes or sends anything after it.
  This includes work started from a callback the core runs (a warning subscriber that calls `lock()`): the
  core checks the session again after every callback and before every request to the server. `reset()` works while locked.
- `sync_now` starts by fetching the vault header from the server. When it differs from the local copy, the core
  verifies `vault_id` and `check` with the master key it holds (`FORMAT.md` §3) and then replaces `header`
  atomically with the canonical form of the new one. When the verification fails, `sync_now` returns `Corrupt` before reading the log and
  changes nothing. No caller has to do anything else for a password change to arrive: after the password is
  changed on another device, a device accepts the old password until its next successful sync, and only the new
  one afterwards. The recovery key always works.
- `passwd` in the command line tool: when the reply to the header replacement is lost, the tool reads the
  header back and reports success exactly when the server holds the header it sent.
- The command line tool uses one state directory as both `data_dir` and `cache_dir`, and keeps its import memory
  (source paths, file keys, pending appends) in `writer.db` there, a SQLCipher 4 database with default settings
  keyed with `K_local`.
- `store.db` and `writer.db` are created only when the file is absent, and appear under their final name only
  once they are complete. An existing file that is empty, cut short, or lacks its tables is `Corrupt`, like one
  that fails authentication: it is never filled in again, because that would forget what was imported.
- The Android app follows the same rule for everything it stores itself: it keeps no decrypted thumbnail, image,
  video or file name on disk, and it stores the session key only wrapped by a non-exportable Android Keystore
  key. Its `Lock` action erases that wrapped key, so the next start asks for the password. Three things in the
  app's storage are not encrypted with the vault keys, and none holds vault data: Android's own job scheduler
  database (WorkManager; the app puts no name, id, address, token or other vault data into a work request),
  the wrapped session key, and the device preferences (mobile data allowed, free-space reserve, paused for
  low space).
- Builds before this rule kept an unencrypted `index.sqlite` and `writer.sqlite`. They were never released and
  there is no migration: when either file is present the open fails with an error that names the file, and
  nothing is deleted.

## 5. Command line: `ssync`

Global options: `--state <dir>` (or `SSYNC_STATE`, default `~/.ssync`). The password comes from `SSYNC_PASSWORD`
or an interactive prompt. For `passwd`, `SSYNC_PASSWORD` is the current password and the new one comes from
`SSYNC_NEW_PASSWORD` or a prompt with confirmation. Exit status 0 on success, non-zero on any failure. Remote paths start with `/` and name nodes by display name; a path that matches more than one node is an error that
says so, and the command does nothing.

| command | effect |
|---|---|
| `ssync init --server <url> --token-file <file> [--device-name <n>]` | create a new vault on an empty server; print the recovery key once. When the vault the server then serves is not the one just created, the command fails, says so, leaves the state directory unconfigured, and still prints the recovery key of the vault it created. When the command cannot learn whether the server stored the new vault (the reply was lost or unusable and the vault cannot be read back), it fails, leaves the state directory unconfigured, and prints the recovery key marked as unconfirmed. Whenever a key is printed, the vault id it belongs to is printed with it, and `join` and `status` print the id of the vault they use: the key belongs to the vault with that id and to no other, whatever password that vault accepts. A server that definitely refused prints no key |
| `ssync join --server <url> --token-file <file> [--device-name <n>] [--trust-checkpoint]` | attach to an existing vault; `--trust-checkpoint` lets this one join bootstrap from the vault's authenticated encrypted checkpoint instead of replaying the whole log |
| `ssync import <local_dir> [--to <remote_dir>] [--no-thumbs] [--jobs <n>] [--repair]` | upload a directory tree; safe to interrupt and re-run |
| `ssync sync [--auto-checkpoint]` | pull and apply new log records (4,096-record pages, next page fetched while the current one applies); `--auto-checkpoint` then publishes a checkpoint when the advertised one is at least 10,000 records behind |
| `ssync checkpoint` | sync, then publish an encrypted checkpoint bound to the complete verified log |
| `ssync gc [preview\|plan\|pending\|retry <manifest> <request>]` | zero-knowledge GC: `preview` (default) summarizes the local live catalog; `plan` syncs and declares a plan; `pending`/`retry` show or retry exactly one frozen declaration. Never deletes anything itself |
| `ssync scrub [--status]` | same as `verify --deep`; `--status` prints the server's last scrub time and corrupt count |
| `ssync sync-folder <local_dir> [--to <remote_dir>] [--include <glob>]... [--exclude <glob>]...` | one pass that mirrors adds, edits, renames and deletes of selected local files into an existing vault directory (see below) |
| `ssync watch <local_dir> [same options] [--interval <s>]` | repeat `sync-folder` every `--interval` seconds (default 2) until stopped |
| `ssync ls [-l] [<remote_dir>]` | list a folder |
| `ssync find <query>` | search names |
| `ssync get <remote_path> <local_path> [--jobs <1-32>] [--resume]` | download and verify one file or a whole folder; `local_path` must not exist. With `--jobs` > 1 or `--resume`, files download in parallel into a private staging directory recorded in an encrypted journal; after an interrupt, `--resume` re-hashes every completed staged file against its authenticated content hash and keeps only those that match, then publishes the tree only if the local index has not moved |
| `ssync verify [--deep]` | check that every blob in the index exists on the server; `--deep` also downloads, decrypts and re-hashes every file |
| `ssync pin <remote_path>` / `ssync unpin <remote_path>` / `ssync pull` | pin, unpin, download pinned content; `pull` syncs first and fails, after downloading, when a record was rejected or a file failed |
| `ssync status` | server address, head seq, node counts, storage stats |
| `ssync passwd` | change the password |

`sync-folder` / `watch` rules (`FolderSyncEngine`, `ssync_core::folder_sync`, Unix only):

- The local folder and the state directory must be disjoint. Per-file state (device, inode, size, mtime,
  ctime, BLAKE3 content hash, node id and seq) lives in encrypted `store.db` tables keyed by an opaque scope
  hash of the destination, the folder identity and its path; no plaintext is written anywhere else.
- `.git`, `node_modules` and `.DS_Store` are always excluded. `--include`/`--exclude` take root-relative
  globs (`*`, `?` within one component, `**` across components; a matched directory covers its subtree);
  exclusions win. Symlinks, devices, FIFOs and sockets are never followed or uploaded.
- An unchanged stamp skips the file; a changed stamp with the same hash only refreshes the cache. A new path
  with the same inode and hash as a vanished tracked path is a rename (a move, not a re-upload).
- Conflict safety: every edit, rename and delete is based on the node and seq this folder last published and
  is committed with a log-head compare-and-swap. If the vault copy changed or vanished remotely, or the
  local file changes while it is read, the pass fails with a conflict and changes nothing for that file.
  A remote file of the same name that this folder did not publish is never adopted or overwritten.
  Only files and directories this folder created are ever removed; a directory is removed only when empty.
- A pass is resumable: an interrupted add reuses its reserved node id so a rerun cannot duplicate it.
- A caller that enrolled a source root by device and inode can require it: `FolderSyncEngine::open_with_root_identity` opens the
  engine only if the descriptor it owns (`fstat`, never a lookup of the pathname) is that directory, and every later sync and remote
  mutation proves it again; `check_root_identity` makes the same comparison on an existing engine before a pass. The two checks are not
  interchangeable: once the name is replaced, a pathname check reads the replacement while the held descriptor still is the enrolled
  directory, and an engine opened after the replacement holds the replacement unless the enrolled identity refuses it. This binds the
  held directory only; it is not a publication-time mount-safety check.

`import` rules:

- It never deletes or overwrites anything on the server and never modifies the source directory.
- A source file is skipped when a previous run already imported the same absolute source path to the same
  remote folder with the same size and modification time. This memory lives in the state directory. A source
  tree that was renamed or moved is a new tree and is imported again; the second copies are harmless and never
  replace the first. An edit made between two completed runs that keeps both the size and the modification
  time is therefore not noticed; inode and change time are not part of this memory, because copying,
  restoring or re-tagging a tree changes them for every file.
- A file enters this memory only with the identity (device, inode, size, modification time, change time) it had
  when its bytes were read.
- A record left over from an interrupted run is never sent again. The next run looks for it in the log by its
  record id. When the log holds it, readable and authenticated, each of its files counts as imported only if
  the server holds every blob the record names for that file (asked one blob per request) and the source
  still has the identity recorded for it; a file that fails either test is imported again as it is now.
  When the log does not hold the record, it is forgotten and its files are imported from the source like
  new files; encrypted chunks kept from the interrupted run may be used again only after the server
  confirmed each of them. When the log holds a record under that id that cannot be read and authenticated,
  the files and folders of the left-over record are reported as failed with its sequence number, by path,
  whether or not they are part of this run's source; later imports are not held up by it; `--repair`
  imports those that are in this run's source as new nodes, and the others stay reported until a run that
  includes them repairs them.
- Every check of the source (identity of the file, the directories above it) that decides whether something
  is sent is made again immediately before the request that commits it, after all other waiting. The
  committing request is sent once: the importer is given a remote that never repeats `append_log` itself, and
  an embedding that wraps the remote in a retry layer must leave `append_log` out of it.
- `RetryRemote::with_rate_limit_retry(RateLimitRetry { attempts, max_wait, budget })` (opt-in, off by
  default) waits out `429 rate_limited` with a `Retry-After` only on read operations (`health`, `stats`,
  `fetch_blobs_batch`, `get_blob`, `has_blob`, `missing_blobs`, `get_vault`, `read_log`, `log_head`,
  `wait_log`). A refusal is returned unchanged once `attempts` resends are used, when one delay exceeds
  `max_wait`, or when the summed delays would exceed `budget`. The transport does not resend writes
  on a `429`. `with_interrupt(TransportInterrupt)` makes its backoffs wake on interrupt and return
  the causing error without another attempt. The CLI read policy uses 3 resends, 5 s per wait, 15 s total.
- Import separately schedules blob PUTs. A definite `upload_busy` with `Retry-After` pauses new
  uploads on the admission floor and reduces PUT concurrency to one for the rest of the import.
  Only the refused ciphertext is rescheduled, at most twice per blob, with a 5 s single-wait limit
  and a 10 s admission deadline per blob once it starts waiting. Cancellation or an exhausted bound
  leaves staged candidates for the next import; it does not replay the log append or reread source
  data to retry a PUT.
- `writer.db` and its side files grow with what is remembered, not with the number of writes a run makes:
  a run over 500,000 small files does not leave or hold a write-ahead log that grows with them.
- A server whose log head is lower than a head it reported earlier in the same run is a protocol error: the
  run stops and nothing is remembered from it. Undoing what the run remembered is durable: the decision to
  undo is recorded in `writer.db` before any request whose answer can trigger it and withdrawn only after a
  durably recorded answer that does not; when the importer dies at any point of this, the next open of
  `writer.db` finishes the undo before anything else, and the copy it needs is kept until then. An undo only
  takes back what the run remembered as imported; it never takes back what the run learned against a file
  (a source check that failed, a file marked to be imported again): after any undo, a file whose source was
  seen to change in that run is imported again, never accepted on a receipt older than that change. What the
  run learned is kept for the source file itself (its path under the import root), not for the destination
  node or folder it was checked against: moving, removing or bringing back a destination folder never makes a
  known change disappear. Every check that fails counts, also one made for a group of files at once (a group
  "unchanged" check that fails marks each file it could not confirm). A failed check of a directory (also the
  import root itself, and an ancestor met while checking one file) marks every file remembered under that
  directory, not only the file being checked; a path the writer once confirmed as a regular file and now
  finds to be a directory (or the reverse) is a change for every receipt at that path.
- Memory of the importer stays within the 1 GiB limit also when a repair is confirmed: confirming a batch
  never holds its expanded paths all at once (in memory or in an in-memory database). The limit counts the
  programs the importer starts (`ffmpeg`) together with the importer itself: for any number of `--jobs` and
  any mix of files (for example sixteen 4K videos at once), the sum stays under 1 GiB; a decoder that would
  not fit waits, and one that cannot fit at all gives no thumbnail (counted, as above).
- A failure that `--repair` reports is cleared when the repair has imported the file or created the folder,
  also when the folder it was meant for was removed meanwhile and the repair created that folder again as a
  new node, and also when another device created that folder again before the repair: a reported failure is
  identified by its source file and requested route, not by which device created the folder. Each
  diagnosis keeps its own sequence number until a repair is confirmed: a later failed repair adds one, never
  replaces an earlier one. `--repair` can always make progress on a failed explicit route, also when another
  device moved an older folder onto it: it either uses that visible folder (by the authenticated observation
  that put it on the route) or creates a new node it can address afterwards.
- A file whose identity changes before any byte of it was read has not used its retry: the retry is for a
  file that changed while it was read.
- The source directory is the one `local_dir` named when the command started. When that name refers to another
  directory before a file is committed, the file fails; nothing is remembered under a path the bytes did not
  come from. The absolute path a file is remembered under is checked the same way: at commit it must still
  lead to the directory the bytes were read from, whatever symbolic links lie on the way.
- A file counts as already imported only while the log record that holds it can still be read and
  authenticated. When it cannot, the file is reported as failed together with the record's sequence number,
  nothing is uploaded for it, and the command exits non-zero. `--repair` uploads such files again as new nodes.
  The same holds for a folder the importer created: while its record cannot be read, the folder and
  everything below it are reported as failed with that sequence number and nothing is created or uploaded
  below it; `--repair` creates the folder again as a new node and imports what is below it into the new folder.
  A later removal or replacement of a node by another record does not change this memory. The memory of a
  folder is kept by its remote parent and name, so naming the same source and remote folder in another way
  (a deeper `local_dir` with a matching `--to`) meets the same rule. A `--to` is resolved to a node first;
  what is remembered about that node does not depend on how its path was spelled, a display-name suffix
  included. A confirmation (a receipt) is tied to the folder node the file was committed into: it never
  counts for another node, also when that node now has the name the first one had, or the first one has
  been renamed to the name that is asked for now.
- New content is only ever placed in a folder that is visible at its remote path now. A folder the importer
  remembers but that has since been removed, moved or renamed is not used for new files; the folder is
  created again by name. Files already imported stay remembered as imported.
- A file whose size, modification time or change time (`ctime`) changes while it is being read is not
  committed; it is retried once and otherwise reported as failed. The command exits non-zero if any file
  failed, after importing the rest.
- `--to` names a remote folder by display names, like every other remote path. Missing folders are created;
  an existing file in the way is an error. A `--to` that matches more than one node is refused before anything
  is sent, a record left over from an interrupted run included.
- Memory does not grow with the size of a file. It grows with the number of source entries and index nodes,
  and stays under 1 GiB for a source of 500,000 entries (files and folders together), however deep the tree,
  however long the names, and however many of them are reported as failed. A file larger than 500 GiB
  fails with a message that says so (`FORMAT.md` section 5).
- Symlinks and special files are skipped and listed. Names that are invalid under `FORMAT.md` §5.1 are reported.
  A regular file with several hard links is imported under each of its paths like any other file. Sibling names
  that become equal after NFC normalization are all reported as failed and none of them is imported, so the
  command exits non-zero until one is renamed.
- Progress (files and bytes done, total, rate) is printed at least every 10 seconds.
- Thumbnails: built in for JPEG, PNG, WebP and GIF; for video and other image formats the `ffmpeg` program is
  used when it is on `PATH`. A thumbnail that cannot be made is counted and never fails the file. A thumbnail
  that was made but could not be uploaded (network error, interrupt) fails the file like any other blob; the
  file is never committed without it, in the interrupted run or in any later one: a thumbnail that was made
  once for these bytes is uploaded or made again, or the file fails. "Made" is the moment the thumbnail
  bytes exist, not the moment a later transaction records it: a kill between the two counts as made, so the
  next run (also one started with `--no-thumbs`) commits the file only with a thumbnail, or fails it. A refusal that concerns one blob only fails that file and the import
  continues with the others; an error that concerns the server or the connection as a whole stops the run.
- A source file whose filesystem reports no change time fails with a message that says so.

`get` of a folder:

- Every file and folder is written under its display name. Children are written in listing order by name.
  When a child's name is already taken in the destination (an equal display name, or a name the destination
  filesystem does not tell apart), it gets ` [<first 8 hex digits of its id>]` appended instead; every such
  rename is printed. Nothing existing is ever replaced.
- A file that cannot be restored (damaged, missing on the server, a name the destination cannot hold) is
  reported and the rest of the tree is restored; the command then exits non-zero. A failed file never
  reaches `local_path` under its own name: when its partial bytes cannot be removed, the tree is not renamed
  to `local_path`; it stays under the `.ssync-part` name and the message says so and names the file.
- When the name with the suffix is taken too, or the destination cannot hold it, that child fails like any
  other file that cannot be restored.
- An interrupted restore is started again into a new destination.
- Memory does not grow with the size of a file or with the length of the path above a folder times the
  number of folders waiting: it stays under 1 GiB for a tree of 500,000 entries however deep the tree and
  however long the names. A destination that the filesystem can hold is accepted however deep it is.
- A file is restored wherever the destination filesystem can hold its path; the length of a whole path is
  no reason to fail a file whose every name is short enough.

`get` writes in one place only: it builds its result under the name `<local_path>.ssync-part` next to the
destination, with every temporary file inside it, and renames it to `local_path`, replacing nothing, as its
last step. A `get` that was killed therefore leaves decrypted data under that one name and nowhere else, and
never something that looks like a finished restore. When that name already exists the command refuses and
names it; the owner deletes it.

`writer.db` and `store.db` carry a schema version. A database with another version is `Corrupt`, decided at
open, before anything is sent to the server. `init` and `join` refuse, before anything is sent, a state
directory that already holds a `writer.db` or `store.db` they did not create in this run; the message names
the file. Like the core, the command line tool creates no file in the state
directory other than those listed in section 4; a write in progress has a name starting with `.ssync-`.

## 6. Android app

Rules for the app on top of the core API. They exist because the vault holds 500,000 files and because the app
is the only place where decrypted data appears.

- Memory does not grow with the size of a folder, a search result, the number of pins or a file. Lists (folder,
  search, offline pins) keep a bounded window of rows around what is on screen and load more as the user
  scrolls; opening a photo shows it at once and loads its neighbours in a bounded window; a shared file is
  streamed, never held whole in memory.
- From any photo or video the user can reach the next and the previous one in the folder, however many other
  files lie between them; the app looks for them in bounded steps without holding the rows it passed.
- A full-size image is decoded only when the app can work out beforehand, from the format, the encoded size
  and the pixel dimensions, that decoding stays inside a fixed memory budget; otherwise it shows the thumbnail
  and offers to open the file in another app. The budget counts every bitmap the decoder returns, an
  auxiliary image (the gain map of an HDR photo) included. Libraries the app uses for playback and decoding
  are configured so that they write nothing to the system log: their messages can contain text from inside
  a file. A list the app builds from several reads (the neighbours of a photo) never shows one item twice
  and never selects an item that is not in it; a change to the folder while the app looks (a sync page that
  removes or adds other files) never makes the next or previous photo unreachable. When the app cannot
  settle which photo is next, it says so and offers Retry; it never shows a shorter set of neighbours as
  if it were complete. Three things are outside
  the rule and stated here as limits: the video player keeps its index of the file, which grows with the
  playing time (about 24 bytes per frame and audio packet); the platform decoders work in their own memory;
  and the platform decoders (Android's image decoder and media codecs, which the app cannot configure) may
  write format diagnostics such as an error code or the pixel size to the system log. The app never hands
  text from inside a file (subtitles, metadata) to a component that logs it.
- A figure the platform cannot give (free space when `statvfs` fails) is shown as unavailable; it never ends
  the app and never stops a screen from showing what the core returned.
- A whole file leaves the core only through `FileReader.read_next`, so it is one version and is checked against
  its content hash. A failed check is shown as an error; a truncated or mixed file is never shown or shared as
  if it were complete.
- Sharing or "open with" hands another app a random, single-file ticket, not a node id. The ticket reads the
  version that was current when the user shared it, shows no other file, and stops working at `Lock`, when the
  app process ends, and after 24 hours. The ticket is handed out after one complete `read_next` pass has
  verified the file, and then serves reads from the same `FileReader`; the app makes no copy of the file on
  disk, encrypted or not.
- After Forget (`reset()`) returns, nothing that started before it shows a status, a message or a
  notification, in this installation or the next one configured in the same process: a fresh setup page
  shows no error of the forgotten installation, and a refresh that fails after a Forget succeeded does not
  replace what the Forget left. A scheduler failure for work of the new installation reaches its controls.
  This includes work already inside a blocking call when Forget begins: a `configure`, `unlock` or other
  call started for the forgotten installation never takes effect on the next one (the core call is
  refused, or its effect is undone before the fresh setup page shows). Forget removes only notifications
  the owner saw listed in its confirmation; one posted after the confirmation stays, or Forget asks again.
  A listed notification is identified by what Android identifies it by (tag and id, and the post time),
  never by its text: a language change between the confirmation and the cleanup does not keep it.
  Leaving a screen (Back, a recreated window) never drops work whose result the app owes: a sync that the
  core finished still schedules the pin downloads it made necessary, and a `Lock` that was pressed is
  carried out even when the window that took the press is destroyed before the call runs. The same holds for
  results: an error of a call submitted from a window (a wrong password, for example) is shown in the window
  that replaces it. Work owed must survive a process kill: pin downloads made necessary by a committed sync
  are found again on the next start in any mode (also a background sync with no change), and a confirmed
  Forget is finished on the next start (the kept notices of a forgotten installation never reappear in a new
  one).
- A successful sync, also one that changed nothing, refreshes every open window: no window keeps a page
  older than the index after the user or the app synced. A folder that the sync removed (itself or an
  ancestor) is not shown with its former children, not even next to an error: the window leaves it for the
  nearest folder that still exists, or shows that it was removed with no rows. Refreshing a window does not
  restart playback of a file whose version did not change: the position and play state stay, and the
  player keeps its source and buffer. This holds for every sync, also one that changed other files: "did not
  change" is decided by the file's own version, never by whether the sync changed anything.
- `Lock` always ends with the vault locked, also when pressed in a window that Android recreated (rotation,
  process restore, multi-window) at any moment around another window's Lock or unlock; share tickets
  cancelled and decoded images dropped from memory, also when erasing the wrapped session key fails. A wrapped
  key that could not be erased is never used again: the next start asks for the password. To that end `Lock`
  does three things that do not depend on each other: it deletes the Keystore key, deletes the wrapped key,
  and stores a "locked" mark; a start restores a session only when the mark is absent and both halves are
  there. One limit remains and the app says so on the unlock page when it happens: when all three fail, the
  device has recorded nothing, and the saved session stays usable until a later `Lock` succeeds.
- No error ends the app or leaves a screen busy forever. A Keystore failure means "no saved session": the app
  asks for the password. Every `SsyncError` is shown as a message that says what happened and what the user can
  do, also when it happens while another app reads a shared file: that app gets a plain read error, and the
  owner sees the message in sSync: it is kept, without any name, until it has been shown, and no later
  message replaces it. A failed `reset` is shown on the page the user is on afterwards. A background
  scheduler that cannot start (its database cannot be opened) never ends the app; viewing local data
  still works. `Corrupt` never causes an automatic reset or deletion; `reset` is reached only through an explicit
  confirmation that names what will be removed from the device; a confirmed `reset` also removes the kept
  messages and notifications of the installation it forgets, after the confirmation has listed them. When
  the background scheduler cannot run, every control that would need it (download now, pin) says so instead of
  doing nothing.
- New files arrive without the user asking: the app syncs when it comes to the foreground and periodically in
  the background, and after every sync that changed something it continues the downloads of pinned folders.
- Low space: the app passes the user's reserve to the core with `set_space_reserve` after every unlock and
  whenever the setting changes (one change at a time, so the value shown is the value enforced), and does no space arithmetic of its own before a call. When a call (pin,
  thumbnail, viewing, sharing) returns `NoSpace`, the app evicts cache with `evict_cache` and calls again; if
  that is not enough it stops downloading and says so; this holds for every way of reading, the video
  player included, which must not retry on its own. Data already on the device stays usable, and nothing
  is evicted while downloads fit above the reserve.
- The server address and token can be changed while unlocked without removing local data.
- The app accepts an `http://` address only after telling the user that the token and the traffic pattern are
  visible on that network unless a private tunnel such as Tailscale carries it, and getting a confirmation.
- Text fields for search and for the server address ask the keyboard not to learn from what is typed.

## 7. Phase 3 Core & Platform API Extensions

These extensions are shared by the platform apps through `ssync-core` and `ssync-ffi`. The caller still
schedules blocking calls off the UI thread; bounded parallel workers operate within those calls, not between
them. Lock, cancellation, version binding, space accounting and zero-plaintext-at-rest rules still apply.
Queue and resume metadata live in SQLCipher `store.db` under `K_local`, never in a platform job payload.
Preview and prefetch never create plaintext temp files; explicit exports retain their destination rules.

### 7.1 Unified Bulk Parallel & Resumable Transfer Engine

- Stream directory entries into a persistent transfer queue using bounded memory rather than building the
  whole tree in RAM. Restart or pause leaves resumable work in the queue; resume after unlock validates
  source identity and skips completed blobs confirmed by `POST /v1/blobs/missing` (for multi-file resumes
  shuffled across files, or single-file resumes of more than 64 chunks; single-file resumes of 64 or fewer
  chunks use individual `HEAD`/`PUT` per `FORMAT.md` §1).
- Use two bounded scheduling lanes: small ciphertext blobs (`< 64 KiB`) go to `POST /v1/blobs/batch` when
  `batch_blobs` is advertised; large files use parallel individual `PUT` chunk workers, adaptive Zstd and
  opt-in same-file delta overwrite (`>= 8 MiB`, `FORMAT.md` §5.4). Check server capabilities and fall back to
  individual blob requests where batching is unavailable; follow the Phase 3 privacy exceptions and batch
  ordering rules (`FORMAT.md` §1).
- Publish up to 1,000 ops per encrypted record with one `POST /v1/log`, subject to the encoded size limit
  (`FORMAT.md` §5), only after the referenced blobs are durable. Publish parent ops before child ops.
- Parallel chunk prefetch serves whole-file reads and tree exports with bounded read-ahead. Fetches may
  complete out of order, but reads return plaintext in file order from one version and verify its whole-file
  hash before reporting completion.

Candidate upload API (Core and FFI):
- `transfer_enqueue(UploadRequest)` returns a local job ID. A ready job with the same parent,
  name, size, mtime and conflict policy is reused. The host must keep its own source association
  for each job ID; the queue never stores a source path or platform handle. `transfer_list(offset,
  limit)` returns newest-first pages of up to 1,000 jobs, with acknowledged progress for unfinished
  jobs and the published node ID for completed uploads.
- `transfer_run(id, source, progress, cancel)` drives one job. `transfer_run_queue(max_jobs, sources,
  progress, cancel)` drains ready work in groups of at most `max_jobs` (1–1,000). The caller resolves
  a `ByteSource` by job ID. A source error fails that job alone. Group progress restarts each group;
  consult the job rows for durable progress.
- `transfer_run_with_options` and `transfer_run_queue_with_options` take the same arguments plus
  `TransferRunOptions { upload_busy }`. `RetryInline` is the legacy default; `Defer` returns the
  first typed `UploadBusy` (and its retry hint) without inline busy retries. In-flight work is
  joined, acknowledged chunks are journaled, and unfinished jobs remain queued. This per-call
  option does not change admission wait deadlines or network retries. Batch busy refusals already
  defer in both modes. The host owns when to start another run.
- `transfer_run_queue_eligible` is the queue run restricted to an explicit snapshot of job IDs. Core:
  `(eligible: &[u64], max_jobs, sources, progress, cancel, TransferRunOptions)`. UniFFI:
  `(eligible, max_jobs, sources, progress, cancel)`, always with default options (`RetryInline`);
  there is no UniFFI eligible variant that takes options.
  - `eligible` fixes which jobs the whole call may touch; `max_jobs` (1–1,000) only caps the group
    size, and the ID filter applies before that cap. The call drains groups until no eligible job is
    ready and returns the number completed. IDs that are unknown or not ready are not selected.
  - An empty list returns 0 and runs nothing; it never means "all". `max_jobs` outside 1–1,000, more
    than 1,000 IDs, or any ID above `i64::MAX` fails with `InvalidArgument` before any work.
  - Focus applies only within the set: active-subtree jobs first, then oldest first, and a focus
    change is honored between windows by reselecting among eligible jobs.
  - Excluded rows are never selected, never passed to `sources`, and never modified. Cleanup after
    an error or interruption returns only eligible `Running` rows to `Queued`.
  - Under `RetryInline`, an `upload_busy` refusal of an individual `PUT` is retried inline at most
    twice (three attempts; none if the retry hint exceeds 5 s). Exhaustion is a call-level typed
    `UploadBusy` with its retry hint, not a per-row failure: the busy job and eligible jobs not yet
    reached stay `Queued` with no row error and their journals, and a later call can finish them.
    Source errors still fail only their own job.
  - The client builds the snapshot from its own job IDs (`transfer_enqueue`, `transfer_list`), keeps
    a source for every eligible ID, splits more than 1,000 IDs across calls, and calls again for
    jobs enqueued later. After an error it re-reads job rows instead of inferring per-job state and
    decides when to retry. The one-driver-per-session rule below still applies.
- An interrupted run preserves its journal and retryable jobs. Resume revalidates journaled source
  digests, checks acknowledged blobs are still on the server, and uploads only what is missing if
  the source is unchanged. Blobs uploaded just before a crash may lack a committed journal entry
  and be sent again. Short resumes use individual `HEAD`s; long single-file resumes use `missing`.
- Only one driver can run per vault session. To stop an active driver, signal its `CancelToken` and
  wait for the call to return. `transfer_cancel`, `transfer_resume`, and `transfer_remove` then
  change durable job state; they return `Conflict` while a driver is running. Removing a row does
  not remove its published node or delete remote blobs.
- Core `upload_stream` (including one-shot folder-sync writes), the durable upload driver and CLI
  `import` write v2 content for new uploads, with 4 MiB chunks below 256 MiB and 8 MiB chunks up to
  1 TiB. Files over 1 TiB and up to 2 TiB require advertised `blob_16m_framed` and use 16 MiB
  chunks. Older queued/import stages resume with the encoding that produced their existing blobs.
- Core/FFI `writer_options()` and `set_writer_options(WriterOptions { compression, delta })` require
  unlock. They persist per vault in SQLCipher and both default to enabled. Adaptive Zstd only keeps
  significant savings and avoids already compressed media. Durable jobs keep the compression setting
  taken at enqueue; delta is selected when a group starts. CLI `import --no-compression` disables
  adaptive Zstd for fresh chunks. CLI import detects unchanged source receipts but does not perform
  same-node overwrites.
- Delta reveals that particular chunks are equal **between versions of the same node**, never across
  nodes. Eligible overwrites (at least 8 MiB) may reuse same-index chunks based on local fingerprints
  bound to the authenticated node version. Changed chunks use a fresh slot; no cache, a different
  layout, 16 extra slots or more than half the chunks changed causes a full fresh-key upload.
  A supplied thumbnail also uses a full upload so it can be encrypted under the new slot-0 key.
  Disabling delta discards the fingerprint cache and prevents reuse on subsequent uploads. It cannot
  hide equality that previous versions already exposed. If the base changes between planning and
  publication, the writer refuses to publish the stale delta. These controls are API-level, not
  shipping platform UI controls.
- Multi-file shuffled resume probes remain outstanding. `export_file_parallel` provides opt-in
  bounded single-file read-ahead; `export_file` keeps its sequential behavior.

Candidate export API (Core and FFI, same store and session as the upload queue):
- `export_enqueue_file(node_id, dest_dir, name)` and `export_enqueue_tree(dir_id, dest_dir, name)`
  return a local job ID (`name` defaults to the display name). `dest_dir` must already exist and
  must not be inside `data_dir` or `cache_dir`; its device and inode are pinned at enqueue. Every
  reopen walks one component at a time without following links and re-checks the pinned identity;
  a replaced or vanished destination fails that job without writing anywhere. Job rows, directory
  rows and entry rows (names, destination path, progress digests) live only in the encrypted store.
- `export_list(offset, limit)` returns newest-first pages of up to 1,000 `ExportJob` records
  (`kind`, `state`, `node_id`, `dest_dir`, `name`, `feeding`, `files_total/done/failed`,
  `bytes_total/done`, `error`). `bytes_total` and `files_total` keep growing while `feeding` is
  true: a folder is walked into the journal one page of 256 children at a time with a durable
  cursor, so a tree of any size is never materialized in memory.
- `export_run_queue(max_jobs, progress, cancel)` settles up to `max_jobs` jobs, active subtree first
  and oldest first within each tier. On a focus change, the driver yields to a higher-ranked job
  at a feed, entry or fsynced read-ahead boundary. A yield preserves both the walk cursor and
  verified staged prefixes, and does not spend a job slot. Continuous navigation can make the
  call return early with jobs still queued; a zero completion count does not imply an empty queue.
  Each entry is bound to the exact version (`src`, `op`) and display name it had when fed; a later edit, move or delete
  fails only that entry ("source changed"), never mixing two versions in one output. Entries are
  written through a bounded read-ahead window; each fsynced prefix is journaled with its BLAKE3
  digest, and a restart trusts exactly that prefix (re-hashed on reopen) and refetches nothing else.
  The whole file is verified against the bound version's `content_hash` before a no-replace rename
  publishes it; an existing name is never replaced (the alternate `name [node8]` is tried, then the
  entry fails). A folder appears under its name only once every entry is complete.
- Failure classes: a changed source fails its entry; a changed destination or staging object fails
  its job; lock, cancellation, policy, network or disk errors fail the call and leave the job
  `Queued` with its journal. Staging files and a folder's staging root are created exclusively and
  trusted only by journaled device and inode: a name that is occupied but not journaled is left
  alone for a fresh random one.
- `export_cancel(id)`, `export_resume(id)` and `export_remove(id)` behave like their upload
  counterparts, including `Conflict` while the one export driver is running. Remove deletes staging
  objects the job still owns and leaves completed outputs in place.

### 7.2 Focus-Priority Queue

`set_active_folder(Option<Id>)` is exposed through Core and FFI for the folder currently in view;
`None` clears foreground priority. Tier 0 is the active folder's work; Tier 1 is work from previously
active or background folders. Switching folders prioritizes the new Tier 0 at the next schedulable
work boundary and demotes old work without discarding jobs, verified bytes, or progress. This policy
is the target for all work classes. Core pins and the callable thumbnail consumer implement bounded
batch windows below; durable uploads and exports reselect jobs cooperatively between windows.
Export priority uses each job's source node, including a tree job's root, not individual entries
inside a tree job. Platform consumer wiring and exact-pair/device acceptance are separate gates.

C5 candidate API details (Core/FFI):
- Core `Vault::set_active_folder(Option<ssync_format::Id>) -> Result<()>`; FFI uses
  `Option<String>` with canonical 32-character lowercase hex IDs. `active_folder()` returns the
  current selection in the corresponding representation. Only visible directories (including root)
  are accepted; nonexistent/invisible IDs return `NotFound`, files return `InvalidArgument`.
- The legacy setter remains last-writer-wins and invalidates any leased owner/demand. New hosts use
  `begin_focus() -> String`, a random session-only window lease, then
  `replace_focus(owner, revision: u64, folder, thumbnails: Vec<String>) -> bool`. A strictly increasing
  revision rejects out-of-order navigation callbacks; stale owners/revisions return false without
  mutation (FFI still validates folder-ID syntax). Claim leases in host window-open order, before
  launching asynchronous navigation callbacks. `release_focus(owner) -> bool` clears only that
  owner; call it on leaving Browser. Root (`Some(ROOT_ID)`) and back/clear (`None`) are distinct.
  Lock/Forget clears leases and demand.
- `replace_focus` validates atomically and accepts at most 256 thumbnail IDs (duplicates coalesced).
  Foreground requires both current demand and live membership in the active subtree. Scrolled-out
  and old-folder demand demotes to a FIFO, even within the same folder. At capacity, new demand
  wins and the oldest pending background entries are evicted; cached bytes are never discarded by
  navigation. Deleted/invisible nodes are pruned. `thumbnail_step(owner)` drains up to four
  same-tier files and returns `{id, revision, bytes?, failed}`. `thumbnail_step_budgeted(owner,
  max_bytes)` is the same pump sized by payload: as many same-tier files as `max_bytes` admits at
  the largest authenticated thumbnail ciphertext seen this session (1 MiB + 41 bytes before any)
  plus its 37-byte reply frame. This is a dispatch estimate, not a hard transfer limit: unknown
  thumbnails can be bigger than the estimate and misses or truncated replies can require individual
  reads. HTTP batch replies are capped at 256 ids and 32 MiB. Selection also accounts for space above
  the reserve and in-flight claims (at least one file); cache publication requires space for the
  actual ciphertext. The window stays at four files until a batch reply confirms
  the route, so a v1 server's per-file fallback is bounded as before. Replies already dispatched may cache
  after navigation. A retired owner gets `Cancelled`; results from an older revision of a live lease
  retain that revision. Hosts must still compare owner AND revision before displaying results since
  navigation can occur after the call returns. File failures are isolated; admission, transport and
  session failures fail the call. `None` bytes with `failed=false` means no thumbnail. Hosts drive
  the pump; there is no automatic UI or worker integration.
- Pins and thumbnails dispatch at most three foreground windows before a ready background window.
  Fairness debt survives focus changes. Pins rotate IDs per tier; thumbnails preserve FIFO in a tier.
  One driver per class/session prevents duplicate concurrent windows (`Cancelled` on contention).
  Policy admits new network reads, not local verified reads. Fairness is a dispatch-count bound
  (whole-file pin verification can take longer), not a wall-clock guarantee or a guarantee for
  uploads/exports.
- Core consumers use `fetch_blobs_batch` for 2–4 distinct blobs, one part per file, reserving at most
  16 MiB worst-case payload per request (transport reply cap 32 MiB). Singletons use ordinary GET.
  Unsupported (`NotFound`), omitted/truncated and missing items fall back to ordinary verified reads;
  auth/transport errors are not disguised as unsupported. Digest and per-file AEAD checks precede
  cache publication. Pins fetch at most one missing content part per file per window, retaining
  whole-file verification before completion. Tiny byte budgets dispatch one file (one-blob overshoot).
  Failure tracking is capped at 256 files/call; partial progress can be drained in another call.
- Pins lazily add an encrypted `pin_ready(id,parent)` projection/index with transactional triggers
  for queue insert/delete and node moves, without changing v5 format. Tier selection still uses a
  recursive SQL subtree; 100k/500k latency and memory are not qualified. `pin_foreground(id) -> bool`
  exposes live subtree overlap for pin status, separately from completion and policy admission.
- `FocusQueue<T>` is a bounded FIFO helper with the same 3:1 service rule, not persistent storage.
  Parallel pin streams, platform binding integration and device tests remain open.

### 7.3 Bandwidth, Schedule & Folder Sync

- The shared policy engine enforces upload/download bandwidth caps, a Wi-Fi/LAN-only option, allowed time
  windows, and explicit pause/resume. A policy block suspends new network work without discarding queued
  work; pin, thumbnail and transfer priority does not override the policy. Verified local reads still work.
- Candidate controls: `set_transfer_policy(TransferPolicy { paused, wifi_lan_only, windows })`,
  `set_network_class(NetworkClass)`, and `transfer_policy_block() -> Option<PolicyBlock>` (all
  return `Result` and require unlock). `NetworkClass` is host-reported `Unknown` (initial), `Offline`,
  `Wifi`, `Lan`, or `Cellular`; core does not infer connectivity. Offline blocks transfers; unknown
  and cellular are blocked when Wi-Fi/LAN-only is enabled. This is interface classification, not
  a guarantee that the server is on a private LAN. Foreground priority never overrides a block.
- `TimeWindow { start_minute, end_minute }` describes a daily **UTC**, half-open interval.
  Start is 0..1439; end is 0..1440. Start > end crosses midnight; equal endpoints are rejected.
  Empty windows means all day; multiple windows are ORed (maximum 32). Invalid updates are atomic
  no-ops. Schedule evaluation uses wall time on each admission, including retries, not elapsed time;
  missing wall time fails closed for scheduled work. There is no timezone/DST conversion in core.
- Policies and connectivity are session-local, reset on lock/reset, with default unrestricted policy.
  Hosts must reapply saved policy/connectivity after every unlock **before** starting workers.
  `set_transfer_limits(upload_bps, download_bps)` remains the separate aggregate per-direction
  bandwidth control (0 = unlimited). It paces blob bytes only: uploads before dispatch, downloads
  after the bounded body arrives. It is average cooperative pacing, not socket-level peak shaping.
- A blocked blob cache miss or upload dispatch returns `SsyncError::PolicyBlocked`, distinct from
  cancellation or file failure. `transfer_policy_block` reports `Paused`, `Network`, or `Schedule`
  (in that precedence). Calls do not sleep indefinitely or create background timers; the host retries
  when admission changes. An already dispatched reply is allowed to authenticate and publish even
  if policy changes mid-flight, retaining verified pin/cache progress. Local cache reads and metadata
  sync/maintenance are not blocked. Upload final publication is gated too, including empty files;
  an already dispatched append cannot be undone. Use the durable queue to resume uploads after a
  policy error; legacy one-shot uploads are not resumable across calls.
- `FolderSyncEngine` supports continuous and selective subfolder sync with exclude globs. Its mtime/inode/hash
  state cache stays encrypted in SQLCipher `store.db`; it shares transfer scheduling, resume and conflict
  rules rather than bypassing them.
