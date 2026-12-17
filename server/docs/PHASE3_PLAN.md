# sSync Phase 3 Master Plan (Unified High-Scale, Protocol v2 & Multi-Platform Parity)

> **Status:** ACTIVE DIRECTIVE (effective immediately after Studio finishes Phase 2 Round 33)
> **Owner:** `aof`
> **Effective Date:** 2026-12-01
> **Scope:** `sSync-server` + `sSync-client` (Shared Rust Core / Net / Format / FFI / CLI + Android + macOS + iOS)
> **Execution Model:** Dual-host parallel (`studio` + `mac`) with **machine-neutral swappable work packets**

---

## 1. Strategic Policy & Unified Transition

1. **No Phase 1 Production Rollout:** Phase 1 will **not** be deployed for real production data. Because there is no legacy production dataset to migrate or preserve, we will harden the protocol, blob format, storage engine, and all clients thoroughly **before first real use**.
2. **All Work Converges into Phase 3:**
   - **Baseline:** Studio's Round 33 verified Phase 2 (`sSync-server` GC + Checkpoint + Per-Device Tokens/Audit + Scrub/Health + Rate Limits, and `sSync-client` Android Phase 2) becomes the convergence base.
   - **macOS & iOS Catch-up + Leapfrog:** `feat/macos-app` (Phase 1 V2 UX, `18cbb3d`) and `feat/ios-app` (Phase 1 Round 18 `0/0/0`, `a17e7e4`) do **not** run a separate standalone Phase 2 cycle; they converge directly with Studio's Phase 2 Rust Core and advance straight to full **Phase 3 parity** alongside Android and Server.
3. **Zero-Compromise Release Bar:**
   - Every work packet and final integrated build must pass its automated verification gates AND independent multi-angle reviews to **`MUST-FIX = 0` and `SHOULD-FIX = 0`**.
   - **Zero-Knowledge & Local-Lock Invariants (`FORMAT.md`, `CLIENT_API.md` §9) remain strictly non-negotiable:**
     - Server never holds keys, never sees plaintext names/paths/contents.
     - Clients keep zero plaintext at rest and zero plaintext preview temp files (SQLCipher 4 with `K_local`, memory wipe on lock, Android `w4-scan.py`, iOS 12-marker Release binary check).
   - **No production deploy to CazNas and no merge to `main`** without explicit human approval from `aof`.

---

## 2. Current Baseline & Wave 0 Branch Convergence

### 2.1 Starting Snapshot (Pre-Wave 0)
| Repo / Branch | Host | Current Commit | Current Phase |
|---|---|---|---|
| `sSync-server` (`main` + Studio Phase 2) | Studio | `cfc22bc` on `origin/main` + Studio R33 WIP | Phase 2 (Round 33 qualifying) |
| `sSync-client` (`feat/android-parity`) | Studio | `da182ad` on `origin` + Studio R33 WIP | Phase 2 (Round 33 qualifying) |
| `sSync-client` (`feat/macos-app`) | Mac | `18cbb3d` (local on Mac, unpushed) | Phase 1 (V2 UX) |
| `sSync-client` (`feat/ios-app`) | Mac | `a17e7e4` (pushed to `origin/feat/ios-app`) | Phase 1 (R18 `0/0/0`) |

### 2.2 Canonical Phase 3 Git Topology (Single Shared Trunk for Both Hosts)
To let `studio` and `mac` run in parallel and swap any task cleanly without polluting `main`:
- **`sSync-server` integration branch:** `phase3/main` (branched directly from Studio's Round 33 verified Phase 2 commit).
- **`sSync-client` integration branch:** `phase3/main` (branched from Studio's Round 33 verified Phase 2 commit, then cleanly merging `feat/macos-app` and `feat/ios-app` so all 3 platform apps + shared Rust crates live on ONE branch!).
- **Per-packet feature branches:** `p3/<packet-id>` (e.g., `p3/s1-shard-locks`, `p3/c1-net-h2`, `p3/c5-focus-queue`), always branched from and merged back into `phase3/main` via fast-forward or clean merge commit after packet gates pass.
- **Canonical In-Repo Status Board:** Once `phase3/main` is created in Wave 0, commit this plan as `docs/PHASE3_PLAN.md` in `sSync-client` (and synced reference in `sSync-server/docs/PHASE3_PLAN.md`) along with byte-identical `docs/PROTOCOL.md`.

---

## 3. Protocol & Format Upgrades (Contract Freeze Target for `P3-W0C`)

> All additive wire extensions preserve Studio's Round 33 `/v1/*` Phase 2 routes so existing conformance/GC/checkpoint tests stay intact, while introducing explicit capability negotiation and Format v2 (`chunk_v2`) for maximum throughput and compression.

### 3.1 Wire Protocol Extensions (`docs/PROTOCOL.md`, byte-identical in both repos)
1. **Capability Negotiation (`GET /v1/health` & `GET /v1/stats`):**
   - Additive JSON field `"capabilities": [...]` advertising enabled server features:
     `["gc", "checkpoint", "batch_blobs", "fetch_batch", "h2", "packfile", "blob_16m_framed"]`
   - Additive `"protocol_revision": 3` (keeping `"protocol": 1` for backward route compatibility with `/v1/*`, or explicit version bump documented in §8 if any breaking framing change is chosen during `P3-W0C` review).
   - Server blob size ceiling raised cleanly to **`16,781,312` bytes** (`16 MiB + 4 KiB` framing headroom) so `8 MiB` and `16 MiB` plaintext chunks never collide with AEAD/header overhead.
2. **Batch Blob Upload (`POST /v1/blobs/batch`):**
   - `Content-Type: application/vnd.ssync.blob-batch`, `Content-Length` required (`411` if absent).
   - Limits: max **1,024 blobs** and max **64 MiB** total body per request (`413 too_large` above limit).
   - Binary frame layout (back-to-back, no padding):
     `[id: 32 bytes][len: u32_be][ciphertext: len bytes]`
   - Semantics:
     - Server streams and validates every frame's length bounds and BLAKE3-256 hash against `id` **before publishing**.
     - If ANY frame is malformed (`400`) or fails hash verification (`422 hash_mismatch`), **zero blobs from the batch are published** (clean atomic rejection; safe retry).
     - Valid blobs are committed via **group-commit** (1 `sync_dir` per touched shard for loose blobs, or 1 append + `fdatasync` into active packfile for micro-blobs `< 64 KiB`).
     - Idempotent on duplicate IDs (existing blobs are skipped cleanly after hash verification).
     - Reply `200 application/json`: `{"created": <u32>, "existing": <u32>, "bytes_stored": <u64>}`.
   - Integrates with Phase 2 per-token rate limiting, bounded concurrent upload guard, disk-low watermark, and audit log.
3. **Batch Blob Fetch (`POST /v1/blobs/fetch-batch`):**
   - Request `application/json`: `{"ids": ["<64-hex>", ...]}` (max **256 IDs**, max request JSON 64 KiB).
   - Response `200 application/vnd.ssync.blob-batch` (total response capped at **32 MiB**; if next blob would exceed cap, returns `"truncated"` sentinel or stops at frame boundary with header `X-SSync-Batch-Returned: <n>` so client requests remaining IDs).
   - Frame layout: `[status: u8 (0 = ok, 1 = not_found)][id: 32 bytes][len: u32_be][ciphertext: len bytes]` (`len = 0` when `status = 1`).
   - Primary consumers: Active-folder thumbnail burst loading (50–100 thumbnails in 1–2 round trips), small-file pin downloads, and micro-file restore.
4. **Transport Upgrade (HTTP/2 `h2`/`h2c` + Tuned HTTP/1.1):**
   - Server serves both HTTP/1.1 and HTTP/2 (`h2` over TLS / reverse proxy and `h2c` prior-knowledge over private Tailscale/LAN) on the same listener (`hyper_util::server::conn::auto::Builder`).
   - `TCP_NODELAY` enabled on both server and client sockets; HTTP/1.1 read/write buffers raised from `32 KiB` → `256 KiB–1 MiB`; H2 stream window `4 MiB`, connection window `16 MiB`; slowloris & idle timeouts preserved.
   - `ssync-net` fixes TLS connection reuse (removing `!io.is_tls()`, draining/verifying zero unread socket/TLS bytes before pool return, enforcing 15s wall-clock idle cap).

### 3.2 Vault Format v2 Extensions (`docs/FORMAT.md`)
1. **Chunk Blob v2 (`0x02`) — Adaptive Zstd Compression & Re-Keyable Delta Chunks:**
   - Binary layout:
     `0x02 || flags(1) || plain_len(4, u32_be) || nonce(24) || XChaCha20-Poly1305(key CK, nonce, payload, AAD_v2)`
   - `flags`:
     - Bit 0 (`0x01`): `ZSTD` compressed payload. Writers apply adaptive compression ONLY on compressible types (skipping JPEG, HEIC, PNG, WebP, MP4, MOV, MKV, ZIP, 7z, GZ, ZSTD, PDF-stream-heavy or entropy-probe fail) AND only keep compressed bytes if `compressed.len() * 10 < plaintext.len() * 9` (≥10% saving).
     - Bits 1..7: reserved, MUST be `0` (readers reject unknown flag bits as corrupt).
   - `AAD_v2 = "sSync v2 chunk" || vault_id(16) || flags(1) || u32_be(plain_len)`
     - Security proof: chunk ordering, exact file length, and membership are cryptographically bound by `FileInfo` (`chunk_ids` in order + `size` + `content_hash`) inside the `K_log`-authenticated `LogRecord`. Removing `file_size` and `chunk_index` from chunk AAD enables **Same-File Incremental Delta Overwrite** (even when file size changes) without weakening AEAD integrity.
   - Strict decompression bomb defense: readers enforce `plain_len <= chunk_size` and bound Zstd decoder output to exact `plain_len` bytes (rejecting trailing bytes or oversize output before allocation spikes).
   - Full backward compatibility: readers decode both `0x01` (v1) and `0x02` (v2) chunks.
2. **Adaptive Chunk Size & 1–2 TiB Single-File Ceiling:**
   - Writer defaults:
     - File `< 256 MiB` → `chunk_size = 4 MiB` (single chunk = exact file size if `< 4 MiB`).
     - File `>= 256 MiB` → `chunk_size = 8 MiB` (`128,000` chunks = **1 TiB** per file).
     - File `> 1 TiB` → `chunk_size = 16 MiB` (`128,000` chunks = **2 TiB** per file; requires server capability `blob_16m_framed`).
   - Readers accept `65,536 <= chunk_size <= 16,777,216`.
3. **Same-File Incremental Chunk Reuse (Delta Overwrite):**
   - Additive proto3 fields on `FileInfo`:
     ```proto
     uint32 format_version  = 8;  // 0 or 1 = v1, 2 = v2
     repeated bytes key_slots = 9; // additional 32-byte keys (slot 0 = file_key; slot k = key_slots[k-1])
     bytes chunk_key_slots  = 10; // optional: 1 byte per chunk selecting key slot; empty => all slot 0
     ```
   - On overwrite of an existing file (`>= 8 MiB`, opt-in enabled by default for large files):
     - Client computes plaintext BLAKE3 per chunk (compared against encrypted local chunk-fingerprint cache in SQLCipher `store.db`, keyed by `(node_id, node_seq)` — zero plaintext leakage and zero `LogRecord` bloat!).
     - Unchanged chunks reuse their existing `(blob_id, old_key_slot)`; modified/new chunks are encrypted under 1 freshly generated 32-byte key appended to `key_slots` (with fresh 24-byte nonces).
     - Auto-compaction / full re-key whenever `key_slots.len() >= 16` or changed chunks exceed 50% of the file.
4. **Updated Privacy Threat Model (`FORMAT.md` §1):**
   - Explicitly specify batching & delta rules so reviewers and security audits have zero ambiguity:
     - **Batch upload (`POST /v1/blobs/batch`) & Batch fetch (`POST /v1/blobs/fetch-batch`):** Writers/readers SHOULD mix micro-blobs across distinct files in shuffled order and avoid placing multiple chunks of the same large file in one batch.
     - **Resume check (`POST /v1/blobs/missing`):** Multi-file resumes shuffle IDs across files; single-file huge resumes (>64 chunks) MAY use `POST /v1/blobs/missing` (explicitly documented as equivalent to timing correlation for a single uninterrupted stream).
     - **Same-File Delta Overwrite:** Server observes that unchanged blob IDs remain referenced across a file version update (same-file only, NEVER cross-file deduplication); users/vaults requiring strict full-rekey unlinkability can disable delta overwrite via client setting.

---

## 4. Complete Phase 3 Work-Packet Matrix (Parallel & Host-Swappable)

> **Legend — Host Affinity:**
> - `ANY` = Pure Rust / Protocol / Core / CLI — **can be claimed or swapped between `studio` and `mac` at any time!**
> - `STUDIO` = Requires Linux crash/ext4 suite or Android AVD (`ssync-api36` + `w4-scan.py`). *(Android unit/build prep can still be swapped to Mac if needed.)*
> - `MAC` = Requires Xcode / SwiftPM / macOS NFS mount / iOS Simulator & Device Release checks.

### Wave 0 — Convergence & Contract Freeze (Blocking Gate Before Parallel Waves)

| Packet ID | Repo | Scope & Owned Paths | Depends On | Host | Acceptance Criteria |
|---|---|---|---|---|---|
| **`P3-W0A`** | `sSync-server`, `sSync-client` | Studio finishes Round 33 (`pipe_mx4l5z5ppwmu`), pushes verified Phase 2 commits to `origin`, creates `phase3/main` on `sSync-server` and reports finalized Phase 2 SHAs + Trash/GC/Checkpoint contract. | R33 active | `STUDIO` | R33 `0 MUST-FIX / 0 SHOULD-FIX`, pushed to `origin`, exact SHAs reported via Agent Mail. |
| **`P3-W0B`** | `sSync-client` | Push `feat/macos-app` (`18cbb3d`), branch `phase3/main` from Studio's R33 `feat/android-parity`, cleanly merge `feat/macos-app` + `feat/ios-app` (`a17e7e4`) into `phase3/main` with zero regressions across Rust workspace, macOS SwiftPM, iOS SwiftPM, and Android build. | `P3-W0A` | `MAC` *(or `ANY` after `feat/macos-app` pushed)* | Unified `phase3/main` pushed to `origin`; `cargo test --workspace` + clippy 0w + Mac/iOS SwiftPM compile & pass. |
| **`P3-W0C`** | Both repos | Freeze & commit byte-identical `docs/PROTOCOL.md`, updated `docs/FORMAT.md`, `docs/CLIENT_API.md`, `docs/SERVER_CONTRACT.md`, and `docs/PHASE3_PLAN.md` (status board) on `phase3/main` of both repos. | `P3-W0B` | `ANY` | Byte-identical `PROTOCOL.md` check passes; all Section 3 contracts fully specified & unambiguous. |

---

### Track S — `sSync-server` High-Throughput Storage & Transport (`sSync-server` on `phase3/main`)

| Packet ID | Owned Paths (`sSync-server`) | Summary of Work | Depends On | Host | Acceptance Criteria |
|---|---|---|---|---|---|
| **`P3-S1`** | `crates/ssync-server/src/blobs.rs`, `src/blobs/*` | **Per-Shard Locks (256 shards) + Eliminate Double Read-Back + Group-Commit `sync_dir`:** Replace global `self.publish` mutex with 256 prefix-sharded locks; trust streaming BLAKE3 verification during temp write (verify collision only on `AlreadyExists` under shard lock); batch/coalesce `sync_dir` across concurrent writes on the same shard; raise blob framing cap to `16,781,312` bytes. | `P3-W0C` | `ANY` *(Default: `STUDIO`)* | Concurrent 16-worker single-PUT throughput (micro and loose) is diagnostic only: the mandatory ≥4x threshold was cancelled by owner decision (aof), with no replacement blocking threshold and no NVMe venue required solely to prove it. Advisory throughput target (owner decision 2026-12-15, replacing the fixed 4x speedup; non-blocking): good = sustained sSync useful throughput ≥ 0.75 × min(measured CazNas disk throughput, measured actual network/LAN throughput) for the same tested path, direction and units with a comparable workload (upload: NAS write and client→NAS; download/export: NAS read and NAS→client). Actual physical measurements only, not nominal specs, local simulation or the old speedup ratios; a missing, nonpositive or incomparable baseline is not assessed. Below-target or unmeasured results never block release and are not a MUST-FIX/SHOULD-FIX finding or a sign-off item. Prior historical S1 measurements, gate labels, and FAIL verdicts stand as historical diagnostics (not retroactive PASSes) and are distinct from these active owner criteria. Still required: zero torn-write/corruption regressions; all crash & unit tests pass; clippy 0w. |
| **`P3-S2`** | `crates/ssync-server/src/http/blobs_batch.rs`, `src/http/mod.rs`, `src/http/health.rs` | **Batch Endpoints (`POST /v1/blobs/batch`, `POST /v1/blobs/fetch-batch`) + Capabilities Advertisement:** Binary framed streaming batch upload (max 1,024 blobs / 64 MiB, atomic pre-publish validation, group-commit fsync), binary framed batch fetch (max 256 IDs / 32 MiB cap), `"capabilities"` in `/v1/health` & `/v1/stats`, wired into Phase 2 rate-limiter / upload-guard / audit log. | `P3-S1` | `ANY` *(Default: `STUDIO`)* | Conformance tests cover valid, duplicate/idempotent, malformed frame (400), hash mismatch (422 atomic zero-publish), oversize (413), truncation cap, rate-limit/auth; ≥5,000 micro-blobs/sec on LAN loopback. Live batch PASS: `21329.316/s`, integrity `15/15`; exit `3` solely for deferred GC (see `PHASE3_SERVER_STATUS.md`). |
| **`P3-S3`** | `crates/ssync-server/src/transport.rs`, `Cargo.toml` | **HTTP/2 (`h2` + `h2c` auto) + Socket/Buffer Tuning:** Switch server listener to `hyper_util::server::conn::auto::Builder` (HTTP/1.1 + HTTP/2), raise HTTP/1.1 buffer to `256 KiB–1 MiB`, enable `TCP_NODELAY`, tune H2 flow-control windows (`4 MiB` stream / `16 MiB` conn), preserve strict header/body/idle/slowloris limits. | `P3-W0C` | `ANY` *(Default: `STUDIO`)* | Verified over both HTTP/1.1 and H2/H2C with multiplexed concurrent requests; slowloris & idle-close conformance tests pass. |
| **`P3-S4`** | `crates/ssync-server/src/packfile/*`, `src/blobs.rs`, `src/gc.rs`, `src/verify.rs` | **Internal Micro-Blob Packfile Store (`< 64 KiB`) + Fast Scrub:** Transparent append-only packfiles (256 MiB segments + crash-safe index & torn-tail recovery) for blobs `< 64 KiB` (1 `fdatasync` per batch). Full integration with `GET`/`HEAD` (incl. `Range`), `missing`, `fetch-batch`, report-only GC, and **Integrity Scrub** (`verify.rs` sequential packfile scan). | `P3-S2` | `ANY` *(Default: `STUDIO`)* | 100k micro-blobs occupy ≤2 packfiles instead of 100k inodes; torn-append crash recovery test passes. Physical reclamation of GC candidates is deferred to protocol v2, not implemented. v1 remains report-only: sweep returns `409 sweep_disabled` without deleting data. Scrub verifies packed + loose blobs cleanly. |

---

### Track C — Shared Rust Client Engine (`sSync-client/crates/*` on `phase3/main`)

| Packet ID | Owned Paths (`sSync-client`) | Summary of Work | Depends On | Host | Acceptance Criteria |
|---|---|---|---|---|---|
| **`P3-C1`** | `crates/ssync-net/src/**` | **TLS Connection Reuse + HTTP/2 Client + Batch Blob APIs:** Remove `!io.is_tls()` pool block safely (drain/verify zero trailing socket & TLS buffer bytes, enforce 15s idle wall-clock rule); add `TCP_NODELAY`, `256 KiB–1 MiB` buffers, HTTP/2 (`h2`/`h2c`) multiplexed client pool, capability detection, `put_blobs_batch()`, and `fetch_blobs_batch()`. | `P3-W0C` | `ANY` *(Default: `MAC`)* | HTTPS connection reuse verified by TLS handshake counter test (1 handshake for 100 requests); H2 multiplexing & batch endpoints tested against `sSync-server`; clippy 0w. |
| **`P3-C2`** | `crates/ssync-format/src/**` | **Format v2 (`chunk_v2` Adaptive Zstd + Delta Key Slots + Adaptive 4/8/16 MiB Chunks):** Implement `chunk_v2` encode/decode with strict zip-bomb bounds (`<= plain_len <= chunk_size`), adaptive compressibility detector, `FileInfo` additive proto3 fields (`format_version`, `key_slots`, `chunk_key_slots`), adaptive `chunk_size` (4/8/16 MiB up to 2 TiB), and updated `FORMAT.md` privacy enforcement helpers. | `P3-W0C` | `ANY` *(Default: `MAC`)* | Round-trip tests for v1 + v2 chunks, Zstd on text vs skip on JPEG/MP4, decompression-bomb rejection, delta key-slot decode & auto-rekey compaction at 16 slots, 0 clippy warnings. |
| **`P3-C3`** | `crates/ssync-core/src/index.rs`, `src/index/batch.rs`, `src/checkpoint.rs` | **High-Speed `sync_now` + Pipelined Fetch/Apply + Cross-Record Batching + Auto-Checkpoint:** Raise `read_log` page to 4,096 records (RAM-profiled `max_bytes`), overlap network fetch of page `N+1` with decrypt/SQLCipher apply of page `N`, coalesce consecutive small records into `index/batch.rs` SQL fast-path, and polish Checkpoint bootstrap + auto-checkpoint policy. | `P3-C1` | `ANY` *(Default: `MAC`)* | Syncing 100k records runs ≥5x faster than baseline; checkpoint join on 100k files completes in seconds; crash-safe mid-sync resume verified. |
| **`P3-C4`** | `crates/ssync-core/src/transfer/*`, `src/blobs.rs`, `src/upload.rs`, `crates/ssync-writer/src/**`, `crates/ssync-ffi/src/transfer.rs` | **Unified Bulk Parallel & Resumable Transfer Engine + Parallel Prefetch Download:** Lift parallel chunks, resumable encrypted upload journal (SQLCipher 4 `K_local`), and 1,000-op batched `POST /v1/log` into `ssync-core` (eliminating per-file `sync_checked()` and per-file `POST /v1/log` in GUI apps!). Add **Streaming Directory Walker** (bounded transfer working set for M13A: exactly 100 data folders, at most 4,000 files per folder and 400,000 files total; folders need not be full), **Persistent SQLCipher Transfer Queue**, **Small/Large Dual-Lane Scheduler** (`< 64 KiB` → `blobs/batch`, huge files → parallel chunk workers + `blobs/missing` batch resume + Delta Overwrite + Zstd), and **Parallel Chunk Prefetch** (`FileReader::whole`, `export_tree`). | `P3-C1`, `P3-C2`, `P3-C3` | `ANY` *(Default: `MAC`)* | Zero plaintext at rest; 100k-file upload uses windowed buffers and batched logs; mid-upload kill resumes via `blobs/missing` without re-uploading completed chunks; 1% delta uses the strict M13B bidirectional socket-byte bound in `P3-Q1`. Parallel upload and download/export throughput has no fixed 4x speedup gate (withdrawn by owner decision 2026-12-15) and is assessed only against the non-blocking advisory 75% min(measured disk, measured LAN) target defined under `P3-S1`. |
| **`P3-C5`** | `crates/ssync-core/src/pins.rs`, `src/accounting.sql`, `src/focus.rs`, `src/policy.rs`, `crates/ssync-ffi/src/focus.rs` | **Focus-Priority Queue Engine + Bandwidth/Schedule Policy:** Add `set_active_folder(Option<Id>)` across Core & FFI; upgrade `queued` schema (`parent` + subtree priority) so **Tier 0 (currently open folder)** preempts **Tier 1 (previously opened & background folders)** smoothly for **(a) Offline Pins (`pin_download_step` with parallel streams + `fetch-batch`)**, **(b) 2-Tier Foreground/Background Thumbnail Scheduler (`fetch-batch`)**, and **(c) Persistent Transfer Queue (Upload/Export)**. Add **Bandwidth Cap & Schedule Policy Engine** (Wi-Fi/LAN-only, time windows, pause/resume). | `P3-C4` | `ANY` *(Default: `MAC`)* | Unit & integration tests prove: open Folder A → A drains first → switch to Folder B mid-flight → B preempts immediately & A demotes cleanly to background without losing progress; same verified for pins, thumbnails, and transfers. |
| **`P3-C6`** | `crates/ssync-core/src/folder_sync/*`, `crates/ssync-cli/src/**` | **Continuous / Selective Folder Sync Engine + CLI Phase 3 Parity:** Build `FolderSyncEngine` with encrypted SQLCipher mtime/inode/hash state cache, exclude rules (`.git`, `node_modules`, `.DS_Store`, custom globs), selective subfolder include/exclude, and conflict-safe sync. Upgrade `ssync-cli`: `ssync get --jobs N --resume` (parallel resumable restore), `ssync watch` / `ssync sync-folder`, plus `ssync gc` / `ssync checkpoint` / `ssync scrub` parity. | `P3-C4`, `P3-C5` | `ANY` *(Default: `STUDIO` or `MAC`)* | Streaming watch/sync detects add/edit/rename/delete with exclude rules; `ssync get --jobs 8 --resume` restores tree in parallel & skips completed verified files on restart. |

---

### Track A / M / I — Platform Apps (All Converged to Full Phase 3 Parity!)

| Packet ID | Platform & Owned Paths | Summary of Work | Depends On | Host | Acceptance Criteria |
|---|---|---|---|---|---|
| **`P3-A1`** | Android (`android/**`, `crates/ssync-ffi/**` Android glue) | **Android Unified Bulk/Resumable Engine + Bandwidth/Schedule UI:** Replace sequential RAM-only `TransferManager.kt` with `ssync-core` persistent SQLCipher transfer queue + dual-lane bulk upload/export + parallel prefetch download + Zstd/Delta/Schedule/Bandwidth settings; keep WorkManager/ForegroundService zero-secret compliant. | `P3-C4`, `P3-C5` | `STUDIO` *(unit/build swappable)* | `binding_contract.py`, `testDebugUnitTest`, `bindingIntegrationTest`, `lintDebug`, and full `scripts/device-test.sh` (AVD + `w4-scan.py`) pass with 0 plaintext leaks. |
| **`P3-A2`** | Android (`android/**`) | **Android Focus-Priority Queue UX & 2-Tier Thumbnails:** Wire `set_active_folder` on folder navigation; upgrade `BrowserScreen.kt` / `Thumbs.kt` to 2-tier Foreground/Background thumbnail queue backed by `fetch_blobs_batch` (foreground active folder first, recently opened demoted to background instead of dropped/starving); expose Focus-Priority status in Transfers & Offline Pins UI. | `P3-A1` | `STUDIO` | UI tests + AVD verification confirm active-folder thumbnails, pins, and transfers preempt background folders cleanly; `w4-scan.py` clean. |
| **`P3-M1`** | macOS (`macos/daemon/**`, `macos/SsyncMacApp/**`) | **macOS Phase 2 + Phase 3 Core Parity:** Wire real `/v1/stats` & `/v1/health` scrub/disk fields, Zero-Knowledge Blob GC UI (plan preview + confirm sweep + encrypted retry journal), Encrypted Checkpoint UI + fast bootstrap, shared Trash convention, `read_only` token handling; replace sequential `commit.rs` + RAM transfer queue with `ssync-core` Bulk/Resumable/Persistent Transfer Engine + parallel NFS read-ahead prefetch (`nfs.rs`). | `P3-C4`, `P3-C5` | `MAC` | `macos/daemon` Rust tests + clippy 0w + SwiftPM tests + live daemon lifecycle & NFS tests pass; zero plaintext temp files. |
| **`P3-M2`** | macOS (`macos/daemon/**`, `macos/SsyncMacApp/**`) | **macOS Focus-Priority Queue + Continuous/Selective Folder Sync UI:** Wire `set_active_folder` & 2-tier Foreground/Background thumbnail queue (`VaultBrowserViewModel.swift` cancels/demotes prior folder tasks cleanly on `openFolder` + uses `fetch-batch`), priority Pins & Transfers UI, FSEvents-driven Continuous/Selective Folder Sync (`FolderSyncEngine`) with Exclude Rules & Bandwidth Scheduler UI in `SsyncMacApp`. | `P3-M1`, `P3-C6` | `MAC` | SwiftPM tests + live FSEvents continuous sync test + Focus-Priority preemption tests pass; zero leaks on lock/wipe. |
| **`P3-I1`** | iOS (`ios/**`) | **iOS Phase 2 + Phase 3 Core Parity:** Wire real `/v1/stats` & `/v1/health` scrub/disk fields, Zero-Knowledge Blob GC UI (plan preview + confirm sweep + encrypted retry journal), Encrypted Checkpoint UI + fast bootstrap, shared Trash convention, `read_only` token handling; replace sequential `TransferManager.swift` & per-file `sync_checked()` with `ssync-core` Bulk/Resumable/Persistent Transfer Engine + parallel prefetch preview/export. | `P3-C4`, `P3-C5` | `MAC` | Debug & Plain Release SwiftPM tests pass; Rust FFI clippy 0w; EN/TH localization parity 100%; Device Release arm64 12-marker `strings`/`nm` = 0/0. |
| **`P3-I2`** | iOS (`ios/**`) | **iOS Focus-Priority Queue UX & 2-Tier Thumbnails + Settings:** Wire `set_active_folder` on `openFolder`; replace unstructured `thumbnailLoads` in `VaultBrowserViewModel.swift` with 2-tier Foreground/Background thumbnail scheduler (`fetch-batch`) so old-folder tasks never fight active-folder loads; add Focus-Priority indicators in Pins/Transfers + Zstd/Delta/Wi-Fi/Schedule settings; run full Simulator integration + XCUITest + Device Release gates. | `P3-I1` | `MAC` | All 7 iOS Boss Gates pass (Debug + Plain Release SwiftPM, Rust clippy/tests, EN/TH parity, Device Release arm64 12-marker = 0/0, Simulator integration & XCUITests). |

---

### Track Q — Scale Benchmarks, Chaos Testing & Final Independent Reviews

| Packet ID | Scope | Summary of Work | Depends On | Host | Acceptance Criteria |
|---|---|---|---|---|---|
| **`P3-Q1`** | Both repos | **Cross-Platform E2E + Scale & Chaos Benchmark Suite:** Verify correctness and crash safety on Linux (`studio`) and macOS/APFS (`mac`): (1) independent 100k-file batch upload + byte-exact restore + checkpoint join gates; M13A: exactly 100 data folders, at most 4,000 files per folder and 400,000 files total, without requiring full folders (bounded transfer buffers and integrity; checkpoint and join materialize catalog state within encoded-size limits, not constant RAM; direct LAN small-file throughput is OPTIONAL and informational only, with 1,000 files/s as a reference, superseding the prior ≥5,000 files/sec LAN gate and 1,000 files/s blocking threshold; missing or below-reference LAN results never block release); (2) M13B: large file upload up to 4 GB decimal (`4,000,000,000` bytes, not 4 GiB) maximum per file, mid-flight process kill/resume (`blobs/missing`), 1% Delta Overwrite (complete bidirectional `app_tcp_socket_io` (TX + RX) for the overwrite, strictly `<2%` (`<80,000,000` bytes), with byte-exact restore in place of L3 wire for this release), parallel restore and integrity; (3) Focus-Priority preemption across Pins, Thumbnails, Transfers; (4) Server packfile torn-append crash recovery, GC inventory and sweep refusal, Integrity Scrub; (5) Full security audit (`w4-scan.py`, iOS 12-marker, zero-knowledge checks). No M12 Finder/NFS mount release gate; macOS development scope (`P3-M1`/`P3-M2`) is retained separately and does not reintroduce an M12 Finder/NFS mount gate into Q1. | `P3-S4`, `P3-C6`, `P3-A2`, `P3-I2` | `STUDIO` + `MAC` | Benchmark report & chaos evidence archived; all correctness/restore, strict delta socket-byte bound, transfer and catalog memory bounds, chaos, and zero-plaintext security assertions pass. Throughput is advisory as defined under `P3-S1` (no 4x gate); direct LAN small-file throughput is optional/informational only against the 1,000 files/s reference and never blocks release. No M12 Finder/NFS mount release gate (macOS `P3-M1`/`P3-M2` development scope is retained separately). Owner decision 2026-12-16: M11 (Android, functional PASS): pin the app to the fixed peer URL with the exact dynamic port for that run. No OS-level IP enforcement is required; no PF or forwarding. See `PHASE3_SERVER_STATUS.md` for R37 and diagnostic-only M10/R1. |
| **`P3-Q2`** | Both repos | **Independent Multi-Angle Review Loops → `0 MUST-FIX / 0 SHOULD-FIX`:** Run independent multi-angle reviews (Protocol/Crypto/Storage, Core/Concurrency/Recovery, Platform UI/FFI/Security) and fix-reverify cycles until every angle reports `MUST-FIX = 0` AND `SHOULD-FIX = 0` on `sSync-server`, `sSync-client` Core/CLI, Android, macOS, and iOS. | `P3-Q1` | `STUDIO` + `MAC` | Written review artifacts showing `0 / 0` across all angles and platforms; ready for human approval to merge to `main` & deploy. |

---

## 5. Parallel Execution Schedule & Seamless Machine-Swapping Protocol

### 5.1 Recommended Parallel Execution Timeline (Zero Idle Time!)

```text
Wave 0 (Convergence & Contract Freeze):
  Studio: [Finish R33] -> P3-W0A (push server + android Phase 2)
  Mac:    [Push feat/macos-app] -> P3-W0B (merge all 3 clients -> phase3/main) -> P3-W0C (freeze PROTOCOL/FORMAT/PHASE3_PLAN)

Wave 1 (100% Parallel — Zero File Overlap):
  Studio: P3-S1 (Per-Shard Locks) -> P3-S2 (Batch Upload/Fetch) -> P3-S3 (HTTP/2) -> P3-S4 (Packfile Store)
  Mac:    P3-C1 (TLS Reuse + H2 + Batch Client) + P3-C2 (Format v2 Zstd/Delta) -> P3-C3 (Fast Sync/Checkpoint)

Wave 2 (Shared Client Engine — Either Host Picks Next Free `ANY` Packet):
  Mac/Studio: P3-C4 (Unified Bulk Parallel & Resumable Engine) -> P3-C5 (Focus-Priority Queue) + P3-C6 (Continuous Sync & CLI)

Wave 3 (All 3 Platform Apps in Parallel — Zero File Overlap):
  Studio: P3-A1 -> P3-A2 (Android Phase 3 + AVD/w4-scan.py)
  Mac:    P3-M1 -> P3-M2 (macOS Phase 2+3 + FSEvents Sync)
          P3-I1 -> P3-I2 (iOS Phase 2+3 + Simulator/Device Release)

Wave 4 (Cross-Platform Qualification & Release Reviews):
  Studio (Linux + Android) + Mac (macOS + iOS): P3-Q1 (Scale/Chaos Benchmarks) -> P3-Q2 (Independent Reviews to 0/0)
```

### 5.2 Rules for Parallel Work & Swapping Between `studio` and `mac` Anytime

1. **Claim Before Coding:**
   - Run `git fetch origin` on both repos and check `docs/PHASE3_PLAN.md` (on `phase3/main`) + SantaClaude Agent Mail (`msg threads`).
   - Send a short Agent Mail progress note: `CLAIM <packet-id> on <host> branch p3/<packet-id> from <base-sha>`.
   - Never have two hosts edit the same `<packet-id>` or overlapping owned file paths simultaneously.
2. **Branch & Push Discipline:**
   - Every packet lives on branch `p3/<packet-id>` cut from latest `origin/phase3/main`.
   - Push `p3/<packet-id>` to `origin` after every milestone / wave so work is never stranded locally on one machine.
3. **Mid-Flight Machine Swap (Studio ↔ Mac in 3 Steps):**
   - **Outgoing host:** Commit clean WIP (or completed checkpoint) on `p3/<packet-id>`, push to `origin`, and send 1 Agent Mail note: `HANDOFF <packet-id> branch=p3/<packet-id> sha=<sha> remaining=<bullet list>`.
   - **Incoming host:** `git fetch origin && git checkout -B p3/<packet-id> origin/p3/<packet-id>`, verify build/tests, and continue directly!
4. **Landing a Packet onto `phase3/main`:**
   - Packet must pass its local test/clippy/security gates and independent packet review.
   - Rebase or merge latest `origin/phase3/main` cleanly, re-run verification gates, merge into `phase3/main`, update the status row in `docs/PHASE3_PLAN.md` (`DONE(<sha>)`), push `phase3/main`, and send 1 concise Agent Mail milestone note (`DONE <packet-id> sha=<sha>`).
5. **Protocol/Format Sync Invariant:**
   - Whenever `docs/PROTOCOL.md` changes in either repo, the same commit/packet MUST update the twin repo so `cmp sSync-server/docs/PROTOCOL.md sSync-client/docs/PROTOCOL.md` is always byte-identical.

---

## 6. Live Work-Packet Status Board (Canonical Template for `docs/PHASE3_PLAN.md`)

| Packet | Repo | Host Affinity | Status | Assigned Host | Branch / SHA |
|---|---|---|---|---|---|
| `P3-W0A` | Both | `STUDIO` | `IN_PROGRESS` (R33 finishing) | `studio` | pending R33 push |
| `P3-W0B` | `sSync-client` | `MAC` | `PENDING` (depends on `P3-W0A`) | `mac` | — |
| `P3-W0C` | Both | `ANY` | `PENDING` (depends on `P3-W0B`) | — | — |
| `P3-S1` | `sSync-server` | `ANY` | `PENDING` | — | — |
| `P3-S2` | `sSync-server` | `ANY` | `PENDING` | — | Live batch throughput and integrity PASS; not full packet sign-off. |
| `P3-S3` | `sSync-server` | `ANY` | `PENDING` | — | — |
| `P3-S4` | `sSync-server` | `ANY` | `PENDING` | — | — |
| `P3-C1` | `sSync-client` | `ANY` | `PENDING` | — | — |
| `P3-C2` | `sSync-client` | `ANY` | `PENDING` | — | — |
| `P3-C3` | `sSync-client` | `ANY` | `PENDING` | — | — |
| `P3-C4` | `sSync-client` | `ANY` | `PENDING` | — | — |
| `P3-C5` | `sSync-client` | `ANY` | `PENDING` | — | — |
| `P3-C6` | `sSync-client` | `ANY` | `PENDING` | — | — |
| `P3-A1` | `sSync-client` | `STUDIO` | `PENDING` | — | — |
| `P3-A2` | `sSync-client` | `STUDIO` | `PENDING` | — | — |
| `P3-M1` | `sSync-client` | `MAC` | `PENDING` | — | — |
| `P3-M2` | `sSync-client` | `MAC` | `PENDING` | — | — |
| `P3-I1` | `sSync-client` | `MAC` | `PENDING` | — | — |
| `P3-I2` | `sSync-client` | `MAC` | `PENDING` | — | — |
| `P3-Q1` | Both | `STUDIO` + `MAC` | `PENDING` | — | — |
| `P3-Q2` | Both | `STUDIO` + `MAC` | `PENDING` | — | — |
