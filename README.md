# SantaSync

> 🌐 **Language:** **English** | [ภาษาไทย](README.th.md)

[![License: MIT](https://img.shields.io/badge/License-MIT-2563eb.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B%20(2024)-f97316.svg)](server/Cargo.toml)
[![Platforms](https://img.shields.io/badge/Clients-macOS%20%7C%20Windows%20%7C%20iOS%20%7C%20Android%20%7C%20CLI-10b981.svg)](client/)
[![Server](https://img.shields.io/badge/Server-Linux%20%7C%20macOS%20%7C%20Docker-6366f1.svg)](server/)

> **Self-hosted, zero-knowledge, end-to-end encrypted personal cloud and file synchronization platform — combining a high-throughput Rust storage server with native clients for macOS, Windows, iOS, Android, and CLI.**

**SantaSync** unifies the complete client and server stack for private, multi-terabyte media and document vaults into a single repository while preserving a strict cryptographic boundary between [`client/`](client/) and [`server/`](server/):

- **Everything is encrypted before leaving your device:** Filenames, directory trees, thumbnails, metadata attributes, and file chunks are sealed on the client using **XChaCha20-Poly1305**, **Argon2id**, and **BLAKE3**.
- **Zero plaintext at rest — on both server and client:** The server holds zero keys and stores only opaque ciphertext blobs and an append-only encrypted catalog journal. Even on your own unlocked devices, local catalog databases (**SQLCipher**) and cached chunks stay encrypted on disk — opening the app or CLI state folder in Finder or any file explorer reveals zero filenames and zero plaintext.

---

## Client Showcase

### macOS App & Menu Bar (`client/macos/`)
Native SwiftUI **Menu Bar** status popover and full three-column **Vault Browser** window (macOS 15+) with Touch ID unlock, in-memory media previews, **Two-Way Continuous Folder Sync** (`Local ↔ Vault` with `.ssyncignore`), **QR Device Pairing**, **Connected Devices & Last Sync Time** with instant revocation, server quota usage telemetry, shared **Trash** & **Version History** sheets, drag-and-drop conflict resolution, persistent transfer queues, and loopback Finder mount (*Folder* or *Network Drive* mode) powered by `ssync-mac-daemon`.

![SantaSync macOS Client](docs/images/macos-client.png)

### Windows App, System Tray, WinFsp & Cloud Files Drive (`client/windows/`)
Native **WPF Fluent** desktop app (`SsyncWinApp`, .NET 10) with **System Tray** controls and full three-pane **Vault Browser** (list & card-grid views, collapsible Inspector, thumbnails, day grouping, **Two-Way Continuous Folder Sync** with `.ssyncignore`, **QR Device Pairing**, **Connected Devices & Last Sync Time** with live revocation, vault quota progress, shared **Trash**, **Deleted History** & **Version History**, drag-and-drop upload, search, offline pins, transfer queue, and storage maintenance), backed by `ssync-win-daemon`. Features dual-engine Windows Explorer mounting — **WinFsp** read/write virtual drive letter (`S:`) or folder mount (loaded dynamically at mount time with bounded overlay staging, 800 ms idle auto-flush, unmount flush fencing, `FILE_ATTRIBUTE_NOT_CONTENT_INDEXED`, and Explorer/ADS junk filtering) alongside driver-free **Windows Cloud Files API (`CfApi` / `cldapi.dll`)** sync-root placeholders with lazy partial directory enumeration and on-demand in-memory range hydration — plus Windows Hello + DPAPI session keys, password-routed multi-vault support, screen-capture / Recall exclusion (`WDA_EXCLUDEFROMCAPTURE`), concealed clipboard auto-clear, owner-only SDDL DACLs, auto-lock on sleep/screen-lock/idle, and RAM-only previews (images, text, PDF, and Media Foundation `IMFByteStream` audio/video playback) wiped synchronously on lock.

### iOS & Android Mobile Apps (`client/ios/` & `client/android/`)
Native **SwiftUI** (iOS) and **Jetpack Compose Material 3** (Android) apps built over the shared Rust core via UniFFI — featuring biometric session unlock, zero-plaintext local storage, **Android Virtual Drive (`DocumentsProvider` / SAF)** exposing the unlocked vault directly inside Android's native **Files** app and third-party document pickers with streaming zero-plaintext reads/writes and Trash soft-delete, **QR Code Device Pairing** (camera scanner & one-tap QR sharing), **Connected Devices** list with per-device **Last Sync Time** & instant revocation, server quota telemetry, **day-grouped photo/video & device storage pickers** (one-tap whole-day selection, zero-plaintext PhotoKit unlinked-FD streaming on iOS, and Samsung Secure Folder / cross-profile share support on Android), shared **Trash** & **Version History**, instant metadata search, unbounded offline folder pinning, and range-streamed in-memory media playback.

| iOS (`SsyncIOS` — SwiftUI + UniFFI) | Android (`io.acaz.ssync` — Jetpack Compose + UniFFI) |
| :---: | :---: |
| <img src="docs/images/ios-client.png" width="340" alt="SantaSync iOS Client" /> | <img src="docs/images/android-client.png" width="340" alt="SantaSync Android Client" /> |

### Command-Line Interface (`client/crates/ssync-cli/`)
Full-featured Unix CLI (`ssync`) for vault initialization, **QR device pairing** (`ssync devices pair/ls/revoke`, `ssync join --pair`), multi-worker resumable imports and restores, **one-way & two-way continuous folder sync** (`ssync sync-folder --two-way` with `.ssyncignore`), Linux FUSE encrypted mount (`ssync mount`), shared `trash` and `versions` history recovery, online password & recovery-key rotation, checkpoints, garbage collection, and deep end-to-end BLAKE3 verification.

![SantaSync CLI Client](docs/images/cli-client.png)

---

## Key Features

### End-to-End Zero-Knowledge Cryptography
- **Audited Standard Primitives:** Authenticated encryption via **XChaCha20-Poly1305** (fresh 24-byte OS CSPRNG nonces), password key derivation via **Argon2id** (`v0x13`), and domain-separated subkey derivation & content hashing via **BLAKE3**.
- **Domain-Separated Key Hierarchy:** A 32-byte random Master Key (`MK`) derives isolated keys for catalog log records (`K_log`), device-local SQLCipher stores (`K_local`), encrypted checkpoints (`K_checkpoint`), and header authentication (`K_header`), while each file version uses an independent random 32-byte File Key (`FK`).
- **Online Password Change & Recovery Key Rotation:** Re-wrap `MK` atomically with `ETag` / `If-Match` concurrency control to change passwords or rotate the 52-character RFC 4648 Base32 Recovery Key without re-encrypting existing vault data.
- **Memory Hygiene:** Sensitive key structs and decrypted buffers implement automatic `zeroize` on drop.

### Zero-Plaintext On-Device Architecture
- **SQLCipher Local Catalog:** Local indexes, pin state, upload receipts, and restore journals are stored inside encrypted SQLCipher databases (`store.db`, `writer.db`, `restore.db`) locked by `K_local`.
- **In-Memory Media Streaming:** Image previews, PDFs, text, audio, and video byte-ranges decrypt directly in memory on demand (with bounded viewer memory budgets) without staging temporary plaintext cache files, and are purged immediately when the vault locks.
- **Unbounded Offline Pinning & Smart Reserve Guard:** Pin files or entire folder hierarchies for offline availability with no software size ceiling. `DownloadGuard` automatically evicts unpinned cached chunks when free disk space drops below your configured reserve while never touching pinned content.

### Shared Trash, Deleted History & Multi-Version Recovery
- **Cross-Platform Soft-Delete Trash:** Deleting files or folders moves them into a shared, encrypted **Trash** (`/.ssync-trash`) across macOS, Windows, iOS, Android, and CLI (`ssync trash`), with one-click restore to the original parent folder, selective permanent purge, or `Empty Trash`.
- **Configurable Version History & Deleted-File Recovery:** Inspect up to `1–50` historical revisions per file (default `5`), preview or export any historical revision without mutating live files, and promote any past version back to live **Head** — including recovering permanently deleted / Empty-Trashed files from append-only journal history before server GC sweeps unreferenced blobs.
- **Day-Grouped Mobile Media & Device Pickers:** Select photos, videos, and local files grouped by day with one-tap whole-day selection on both **iOS** (PhotoKit zero-plaintext unlinked-FD streaming with bounded multi-batch descriptor pacing) and **Android** (MediaStore + direct folder browser + resilient cross-profile / Secure Folder `ACTION_SEND` sharing).

### Two-Way Sync, Virtual Drives & Multi-Device Management
- **Two-Way Continuous Folder Sync (`Local ↔ Vault`) + `.ssyncignore`:** Bi-directional 3-way reconciliation across CLI, macOS, and Windows with `.ssyncignore` pattern filtering, soft-delete into Vault Trash, and zero-data-loss `.conflict-<device>-<timestamp>` sibling preservation on concurrent edits.
- **Native Virtual Drives Across Desktop & Mobile:** Loopback Finder/NFS & FileProvider on **macOS**, dual-engine **WinFsp** (read/write virtual drive `S:` or folder mount with 800 ms auto-flush overlay) & driver-free **Windows Cloud Files API (`CfApi` / `cldapi.dll`)** on-demand Explorer placeholders on **Windows**, pure-Rust **FUSE** (`ssync mount`) on **Linux**, and Storage Access Framework **`DocumentsProvider`** on **Android** — all streaming ciphertext on demand with zero persistent plaintext cache files.
- **QR Device Pairing, Last Sync Time & Instant Revocation:** Pair new desktop or mobile devices via short-lived single-use `ssync://pair?...` QR codes (leaving the Vault Master Key / password strictly client-side), inspect every connected device's **Last Sync Time** (`last_sync_at_ms`), and revoke lost devices instantaneously (`HTTP 401`) across all platforms.

### Crash-Safe High-Throughput Storage Server (`server/`)
- **Multi-Vault Routing & Per-Vault Quotas:** Host multiple isolated encrypted vaults on a single listener (`/vaults/{vault_id}/v1/*` & `/v2/*` via `--vault` or `--vaults-config`) alongside the root `--data-dir` vault, with optional per-vault logical storage quotas (`--quota-bytes`, `HTTP 507 Insufficient Storage` admission guard, and live `used_bytes / quota_bytes` client telemetry).
- **Automated Offsite Pull-Replication & Zero-Knowledge S3/R2/B2 Backup:** Continuously mirror ciphertext blobs, pack indexes, checkpoints, and journal records to an offsite replica (`ssync-server replicate --follow`) or stream incremental encrypted snapshots to any S3-compatible object store (`backup-s3`, `restore-s3`, `--s3-backup-config`) using pure-Rust AWS SigV4.
- **Append-Only Catalog Journal:** Checksummed, sequenced binary log with atomic cursor updates, real-time long-poll notifications for connected clients, and deterministic valid-prefix crash recovery (`ssync-server recover`).
- **Hybrid Loose & Micro-Blob Pack Storage:** Combines 256-way prefix-sharded loose object storage (with grouped durability fences for large chunks) and high-density **Pack Storage** ([`server/docs/PACK_STORAGE.md`](server/docs/PACK_STORAGE.md)) for small ciphertext objects (`< 64 KiB`), complete with torn-tail recovery and background segment compaction.
- **HTTP/2 (`h2c`) & Framed Batch Protocol (Revision 3):** Serves HTTP/1.1 and prior-knowledge HTTP/2 on a single listener with framed micro-blob batch upload (`POST /v1/blobs/batch`), batch fetch (`POST /v1/blobs/fetch-batch`), missing-blob resume checks (`POST /v1/blobs/missing`), and `Range` streaming.
- **Checkpoints, Two-Phase GC & Bit-Rot Scrubbing:** Publisher-restricted encrypted checkpoints for rapid new-device bootstrap, safe mark/plan + grace-period GC sweeps (plus managed-store reservations), background integrity scrubbing, and offline `verify` / `compare-copy` tooling.
- **Hardened Operations:** Exclusive `0700` ownership & `O_NOFOLLOW` symlink protections (`ssync-ownership`), role-separated named bearer tokens reloadable via `SIGHUP`, token-bucket rate & upload concurrency limits (`Retry-After`), structured JSON audit logs, and live ops telemetry.

---

## Repository Structure

`client/` and `server/` maintain independent Cargo workspaces with zero shared runtime crates, enforcing the strict zero-knowledge wire boundary specified in [`PROTOCOL.md`](client/docs/PROTOCOL.md):

```text
SantaSync/
├── client/                      # Multi-platform client workspace (Rust Core, CLI, macOS, Windows, iOS, Android)
│   ├── crates/
│   │   ├── ssync-format/        # Vault v1/v2 cryptographic primitives, headers, chunks & log codecs
│   │   ├── ssync-net/           # Strict HTTP/2 & HTTP/1.1 client transport (rustls), batching & retries
│   │   ├── ssync-core/          # SQLCipher catalog index, sync engine, offline pins, search & GC
│   │   ├── ssync-writer/        # Chunking pipeline, media thumbnails, resume receipts & conflict handling
│   │   ├── ssync-cli/           # `ssync` Unix command-line client
│   │   ├── ssync-ffi/           # Shared UniFFI bindings for mobile and desktop targets
│   │   ├── ssync-win32/         # Safe Win32 OS primitives (DACLs, nofollow opens, locking) for Windows
│   │   └── ssync-testserver/    # Ephemeral in-process loopback server for client integration tests
│   ├── macos/                   # Native SwiftUI macOS app (`SsyncMacApp`) + `ssync-mac-daemon`
│   ├── windows/                 # Native WPF Windows app (`SsyncWinApp`), `ssync-win-daemon` (WinFsp + CfApi) & `ssync-win-audit`
│   ├── ios/                     # Native SwiftUI iOS app (`SsyncIOSApp`) + `SsyncIOSKit`
│   ├── android/                 # Native Jetpack Compose Android app (`io.acaz.ssync`) + JNI/UniFFI
│   └── docs/                    # Client cryptographic format, API contract, and protocol docs
├── server/                      # Self-hosted zero-knowledge storage server workspace
│   ├── crates/
│   │   ├── ssync-server/        # Production HTTP/1.1 & HTTP/2 server and offline recovery/verify CLI
│   │   ├── ssync-ownership/     # Hardened filesystem ownership, mode, and symlink protection
│   │   ├── ssync-conformance/   # Wire-level HTTP protocol & crash-durability conformance suite
│   │   └── ssync-storage-q1/    # Storage engine invariant and pack compaction harnesses
│   ├── deploy/                  # Docker Compose templates, token generator, backup & restore scripts
│   ├── docs/                    # Server contract, pack storage layout, and deployment runbooks
│   └── Dockerfile               # Multi-stage reproducible Linux release container build
├── docs/images/                 # Client showcase screenshots (macOS, iOS, Android, CLI)
└── LICENSE                      # MIT License
```

---

## Quick Start

### Prerequisites
- **Rust** `1.90+` (Edition 2024) via `rustup`
- **Server Container (optional):** Docker with Compose v2
- **macOS Client:** macOS 15+, Xcode 16+ (Swift 6)
- **Windows Client:** Windows 10/11, .NET 10 SDK, Rust toolchain; [WinFsp](https://winfsp.dev/) is optional (needed only for read/write `drive` / `folder` mounts — Cloud Files `cfapi` uses built-in Windows `cldapi.dll`, and Vault Browser / Folder Sync run without it)
- **iOS Client:** Xcode 16+ with iOS SDK & Rust targets (`aarch64-apple-ios`, `aarch64-apple-ios-sim`)
- **Android Client:** JDK 17+, Android SDK/NDK (API 29+), `cargo-ndk`, and Rust Android targets

### 1. Start the Storage Server (`server/`)

**Run natively:**

```sh
cd server
cargo build --release --locked -p ssync-server

mkdir -p -m 0700 ./ssync-data ./ssync-etc
./deploy/gen-token.sh > ./ssync-etc/tokens
chmod 0600 ./ssync-etc/tokens

./target/release/ssync-server \
  --data-dir ./ssync-data \
  --listen 127.0.0.1:8787 \
  --tokens-file ./ssync-etc/tokens \
  --enable-checkpoint \
  --enable-limits \
  --ops-stats
```

**Or run with Docker Compose:**

```sh
cd server
cp deploy/.env.example deploy/.env
docker compose -f deploy/compose.yaml up -d --build
```

### 2. Initialize & Sync via CLI (`client/crates/ssync-cli/`)

```sh
cd client
cargo build --release -p ssync-cli

# Create a new vault (save the printed 52-character Recovery Key in a safe place)
./target/release/ssync --state ~/.ssync init \
  --server https://vault.example.com \
  --token-file ../server/ssync-etc/tokens

# Import files in parallel, sync catalog, list entries, and verify ciphertext integrity
./target/release/ssync import ./Photos --to /Photos --jobs 16
./target/release/ssync sync
./target/release/ssync ls -l /Photos
./target/release/ssync verify --deep
```

### 3. Build Native GUI Clients (`client/`)

```sh
# macOS Menu Bar + Vault Browser app bundle (client/macos/build/SsyncMac.app)
cd client && ./macos/scripts/build-app.sh && open ./macos/build/SsyncMac.app

# Windows daemon (`ssync-win-daemon`) + WPF Fluent app & unit tests
cd client && cargo build --release --manifest-path windows/Cargo.toml -p ssync-win-daemon
dotnet build windows/SsyncWinApp/SsyncWinApp.sln && dotnet test windows/SsyncWinApp/tests/SsyncWinCore.Tests/SsyncWinCore.Tests.csproj

# iOS XCFramework + generated Xcode project
cd client && ./ios/scripts/build-ios-libs.sh && python3 ./ios/scripts/generate-xcodeproj.py

# Android native libraries + debug APK & unit tests
cd client && ./scripts/build-android-libs.sh
cd android && ./gradlew :app:assembleDebug :app:testDebugUnitTest
```

---

## Documentation Index

| Component | Document | Description |
|---|---|---|
| **Overview** | [`client/README.md`](client/README.md) · [ภาษาไทย](client/README.th.md) | Client workspace guide, architecture, and platform build instructions |
| **Overview** | [`server/README.md`](server/README.md) · [ภาษาไทย](server/README.th.md) | Server workspace guide, CLI flags, environment variables, and operations |
| **Wire Spec** | [`client/docs/PROTOCOL.md`](client/docs/PROTOCOL.md) | Normative HTTP/1.1 & HTTP/2 wire contract between client and server |
| **Crypto Spec** | [`client/docs/FORMAT.md`](client/docs/FORMAT.md) | Key hierarchy, XChaCha20-Poly1305 framing, headers, chunks, and v2 extensions |
| **Client API** | [`client/docs/CLIENT_API.md`](client/docs/CLIENT_API.md) | Core-to-app interface, SQLCipher at-rest guarantees, and transfer scheduling |
| **macOS** | [`client/macos/README.md`](client/macos/README.md) | macOS app & `ssync-mac-daemon` 67-method NDJSON RPC specification |
| **Windows** | [`client/windows/README.md`](client/windows/README.md) | Windows dual-engine mount architecture (WinFsp Drive/Folder VFS & Cloud Files API `cldapi.dll`), security shield, and build guide |
| **iOS** | [`client/ios/README.md`](client/ios/README.md) | iOS architecture, Zero-Plaintext container audit, and Data Protection gates |
| **Android** | [`client/android/README.md`](client/android/README.md) | Android native build pipeline, SAF resilient exports, and memory budgets |
| **Server** | [`server/docs/SERVER_CONTRACT.md`](server/docs/SERVER_CONTRACT.md) | Server crash-consistency invariants, durability fences, and admission control |
| **Storage** | [`server/docs/PACK_STORAGE.md`](server/docs/PACK_STORAGE.md) | Micro-blob pack file layout, torn-tail recovery, and background compaction |
| **Ops Guide** | [`server/docs/DEPLOY.md`](server/docs/DEPLOY.md) | Production deployment, journal architecture, backup, verify, and restore runbook |

---

## License

Released under the [MIT License](LICENSE).
