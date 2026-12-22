# sSync Client

**English** | [ภาษาไทย](README.th.md) · [← Back to SantaSync Root](../README.md)

> **Zero-knowledge, end-to-end encrypted personal cloud and file synchronization client suite — powered by a unified Rust cryptographic core across macOS, Windows, iOS, Android, and CLI.**

`client/` is the multi-platform client workspace of **SantaSync**, a self-hosted, privacy-first file vault engineered for large personal archives and multi-terabyte media libraries. Every filename, folder structure, thumbnail, metadata attribute, and file chunk is encrypted on the client device before leaving it. Even locally on your own device, all catalog indexes and cached data remain cryptographically sealed at rest — inspecting the local vault directory through Finder or any file manager reveals zero filenames and zero plaintext.

The storage backend lives in the sibling [`../server/`](../server/) workspace. The two workspaces share zero runtime code and communicate exclusively over the versioned HTTP wire specification defined in [`docs/PROTOCOL.md`](docs/PROTOCOL.md).

---

## Highlights & Core Capabilities

### 1. End-to-End Zero-Knowledge Cryptography
- **Audited Standard Primitives Only:** Built strictly on **XChaCha20-Poly1305** (24-byte OS CSPRNG nonces per encryption), **Argon2id** (`v0x13`) for password key stretching, and **BLAKE3** for domain-separated key derivation and end-to-end stream verification.
- **Hierarchical Key Isolation:** A random 32-byte Master Key (`MK`) derives domain-isolated subkeys for catalog log records (`K_log`), device-local SQLCipher databases (`K_local`), signed checkpoints (`K_checkpoint`), and header authentication (`K_header`). Each file version receives a fresh random 32-byte File Key (`FK`).
- **Online Key Management:** Change the vault password or rotate the 52-character RFC 4648 Base32 **Recovery Key** online via atomic `If-Match` header re-wrapping — instantly invalidating old credentials without re-encrypting terabytes of existing vault data.
- **Automatic Memory Hygiene:** Sensitive key material and decrypted record buffers implement `zeroize` on drop across the Rust workspace.

### 2. Zero Plaintext at Rest (On-Device Sealing)
- **Encrypted Local State:** Catalog metadata, pins, settings, upload receipts, and resumable restore journals live inside **SQLCipher-encrypted** databases (`store.db`, `writer.db`, `restore.db`) locked by `K_local` (which never leaves the device).
- **In-Memory Media Streaming & Previews:** Cached chunks, offline pins, and thumbnails remain encrypted on disk. Native apps decrypt images, PDFs, text, audio, and video byte-ranges directly in memory on demand (e.g., via custom `AVAssetResourceLoaderDelegate` / bounded media loaders) without writing temporary plaintext cache files, and wipe decrypted memory immediately upon vault lock.

### 3. Instant Global Catalog & Metadata-Only Search
- **Lightweight Tree Synchronization:** Synchronizes the encrypted append-only catalog log — or bootstraps rapidly from a verified encrypted checkpoint — so every device can browse the entire vault hierarchy immediately without downloading file contents.
- **Fast Local Filename Search:** Instant, privacy-preserving search across file and folder names (Unicode NFC normalized) with multi-criteria sorting (`name`, `mtime`, `size`, `taken_at`), breadcrumb navigation, and encrypted image/video poster thumbnails.

### 4. Unbounded Offline Pinning & Smart Storage Guard
- **No Artificial Size Limits:** Pin individual files or entire directory trees for guaranteed offline access, bounded only by physical device storage. New files synced into pinned folders download automatically.
- **Intelligent Cache Eviction:** Viewed unpinned files stay cached for fast repeat access until needed. Configurable free-space reserves (`DownloadGuard`) automatically evict unpinned cache chunks when device storage runs low while strictly protecting pinned offline data.

### 5. Resilient Transfers, Policy Controls & Conflict Safety
- **High-Throughput Rust Transport:** Native `rustls` HTTP/2 and HTTP/1.1 transport supporting framed micro-blob batch uploads/fetches, missing-blob resume checks, optional compression, and opt-in same-file delta chunk reuse for large overwrites.
- **Scheduling & Backpressure:** Persistent upload and export queues with upload/download bandwidth caps, Wi-Fi/LAN-only enforcement, configurable daily UTC transfer windows, and automatic monotonic `Retry-After` cooldowns under server load.
- **Non-Destructive Conflict Handling:** Interactive duplicate resolution (`Skip`, `Overwrite`, `Keep Both`) and concurrent-write preservation ensure conflicting edits from multiple devices never overwrite data silently.

### 6. Soft-Delete Trash, Deleted History & Multi-Version Recovery
- **Shared Encrypted Trash (`/.ssync-trash`):** Soft-delete moves files and directory trees into a synchronized vault Trash across CLI, macOS, Windows, iOS, and Android, preserving original parent metadata for one-click restore alongside selective purge and `Empty Trash`.
- **Configurable Version History (`1–50`, default `5`):** Browse historical revisions of any file, preview or export an older snapshot without changing the live version, or promote any historical revision back to live **Head** — including browsing and restoring permanently deleted / Empty-Trashed files from append-only journal history prior to server GC sweeps.

### 7. Folder Sync, Devices, Quota & Android Files Integration
- **Two-Way Folder Sync (macOS, Windows, CLI):** Three-way reconciliation between a local folder and a vault folder, with gitignore-like exclusions in `<folder>/.ssyncignore`. Desktop apps run it on demand or on a schedule.
- **QR Device Pairing (macOS, Windows, iOS, Android):** Enroll a new device with a single-use pairing code (QR code or pasted link) and then unlock with the vault password or recovery key. The server issues a per-device token; the pairing code carries no vault key.
- **Connected Devices & Revocation:** List paired devices with their **Last Sync Time** and revoke any device's token (requires a read-write credential). Revocation blocks server access; it does not erase data already on that device.
- **Per-Vault Quota:** Apps show used space against the server-enforced vault quota; uploads over quota are refused with `507`.
- **Android SAF `DocumentsProvider`:** While unlocked, the vault appears in the system Files app and document pickers, with browse, search, thumbnails, read, create, write, rename, move and delete (to Trash).

---

## Native Client Platforms

| Platform | Location | Overview |
|---|---|---|
| **macOS App & Daemon** | [`macos/`](macos/README.md) | Native SwiftUI Menu Bar utility + full **Vault Browser** window (macOS 15+). Features list/grid views, Quick Preview lightbox, Trash pane & Version History sheet, drag-and-drop uploads, cut/move, Inspector, persistent Transfers queue, Storage & Server telemetry, Touch ID Keychain unlock, automatic lock (sleep/screen-lock/idle), and loopback Finder mount (*Folder* or *Network Drive* mode) backed by `ssync-mac-daemon`. |
| **Windows App & Daemon** | [`windows/`](windows/README.md) | Native **WPF Fluent** desktop app (`SsyncWinApp`, .NET 10) + System Tray + Rust `ssync-win-daemon`. Features dual-engine Windows Explorer mounting — **WinFsp** read/write virtual drive letter (`S:`) or folder mount (loaded dynamically at mount time with bounded overlay staging, 800 ms auto-flush, owner-only SDDL DACLs, and `NOT_CONTENT_INDEXED`) plus driver-free **Windows Cloud Files API (`CfApi` / `cldapi.dll`)** on-demand placeholder hydration — alongside Two-Way Continuous Folder Sync (`.ssyncignore`), QR Device Pairing & Last Sync Time, three-pane Vault Browser, RAM-only previews (image/text/PDF and Media Foundation `IMFByteStream` audio/video), Windows Hello + DPAPI session keys, password-routed multi-vault support, `WDA_EXCLUDEFROMCAPTURE` Recall/capture shield, concealed clipboard auto-clear, and fail-closed `ssync-win-audit` harness. |
| **iOS App** | [`ios/`](ios/README.md) | Native SwiftUI app powered by `SsyncIOSKit` and UniFFI Rust bindings. Includes Face ID / Touch ID unlock with hardware `.complete` Data Protection and backup exclusion, **day-grouped PhotoKit photo & video picker** with zero-plaintext unlinked-FD streaming and multi-batch upload pacing, Files picker integration, Trash & Version History recovery, tracked Share Sheet & file export cleanup on lock, privacy shield, Light/Dark/System themes, and media lightbox streaming. |
| **Android App** | [`android/`](android/README.md) | Native Jetpack Compose app (API 29+, `arm64-v8a` & `x86_64`) over UniFFI (`libssync_android.so`). Includes BiometricPrompt unlock, `FLAG_SECURE` window protection, **day-grouped MediaStore & direct device folder picker** (compatible with Samsung Secure Folder & cross-profile `ACTION_SEND` shares), compact single-row multi-select bar, Trash & Version History recovery, Storage Access Framework (SAF) crash-resilient exports, Media3 range-streamed video/audio playback, bounded 64 MiB image decode budget, Light/Dark/System themes, and background sync workers. |
| **CLI (`ssync`)** | [`crates/ssync-cli/`](crates/ssync-cli/README.md) | Full-featured Unix command-line client for vault creation, high-concurrency resumable `import` and `get --resume` restores, selective `sync-folder` and continuous `watch` folder mirroring, shared `trash` & `versions` recovery, `passwd` and `rotate-recovery-key`, signed `checkpoint` publishing, two-phase `gc`, `scrub` inspection, and shallow/deep cryptographic `verify`. |

---

## Workspace Architecture

```text
sSync-client/
├── crates/
│   ├── ssync-format/       # Vault v1/v2 cryptographic formats, key hierarchy, AEAD chunk & record codecs
│   ├── ssync-net/          # Strict HTTP/2 & HTTP/1.1 client transport (rustls), batch framing, retry & pacing
│   ├── ssync-core/         # Encrypted SQLCipher catalog, sync engine, offline pinning, search, GC & checkpoints
│   ├── ssync-writer/       # Chunking pipeline, media thumbnails, deduplicated resume receipts, conflict rules
│   ├── ssync-cli/          # `ssync` command-line interface for desktop, automation, and vault administration
│   ├── ssync-ffi/          # Shared UniFFI mobile/desktop bindings over `ssync-core` and `ssync-writer`
│   ├── ssync-win32/        # Safe Win32 OS primitives (DACLs, nofollow opens, file locking) for Windows
│   └── ssync-testserver/   # Ephemeral in-process loopback server fixture for deterministic integration tests
├── macos/                  # SwiftUI macOS app (`SsyncMacApp`) + Rust background helper (`ssync-mac-daemon`)
├── windows/                # WPF Fluent Windows app (`SsyncWinApp`), `ssync-win-daemon` (WinFsp + CfApi), `platform` & `ssync-win-audit`
├── ios/                    # SwiftUI iOS app (`SsyncIOSApp`), `SsyncIOSKit` SwiftPM package, and native FFI crate
├── android/                # Jetpack Compose Android app (`io.acaz.ssync`) and JNI/UniFFI native adapter
└── docs/                   # Normative wire protocol, cryptographic format, and client API specifications
```

---

## Quick Start

### Prerequisites
- **Rust** `1.90+` (Edition 2024) via `rustup`
- **macOS App:** macOS 15+, Xcode 16+ (Swift 6)
- **Windows App:** Windows 10/11, .NET 10 SDK, Rust toolchain; [WinFsp](https://winfsp.dev/) is optional (used only for read/write `drive` / `folder` mounts, while Cloud Files `cfapi` uses built-in Windows `cldapi.dll` and Vault Browser / Folder Sync require no driver)
- **iOS App:** Xcode 16+ with iOS SDK & Rust targets (`aarch64-apple-ios`, `aarch64-apple-ios-sim`)
- **Android App:** JDK 17+, Android SDK/NDK (API 29+), `cargo-ndk`, and Rust targets (`aarch64-linux-android`, `x86_64-linux-android`)

### 1. Command-Line Client (`ssync`)

```sh
# Build the release CLI binary
cargo build --release -p ssync-cli

# Initialize a new encrypted vault (prints the Vault ID and 52-char Recovery Key once)
./target/release/ssync --state ~/.ssync init \
  --server https://vault.example.com \
  --token-file ./bearer.token

# Import a directory tree, sync the catalog, browse, and restore
./target/release/ssync import ./Photos --to /Photos --jobs 16
./target/release/ssync sync
./target/release/ssync ls -l /Photos
./target/release/ssync get /Photos ./RestoredPhotos --jobs 8 --resume

# Mirror a local working folder or verify end-to-end ciphertext integrity
./target/release/ssync watch ./Notes --to /Notes --interval 5
./target/release/ssync verify --deep
```

### 2. macOS Application (`SsyncMac.app`)

```sh
# Build the Rust daemon + SwiftUI app bundle into macos/build/SsyncMac.app
./macos/scripts/build-app.sh
open macos/build/SsyncMac.app
```

### 3. Windows Application (`SsyncWinApp`)

```sh
# Build the Rust Windows daemon (`ssync-win-daemon`: WinFsp VFS + Cloud Files API) and run daemon/platform tests
cargo build --release --manifest-path windows/Cargo.toml -p ssync-win-daemon
cargo test --manifest-path windows/Cargo.toml --workspace

# Build the WPF Fluent solution and run SsyncWinCore unit tests
dotnet build windows/SsyncWinApp/SsyncWinApp.sln
dotnet test windows/SsyncWinApp/tests/SsyncWinCore.Tests/SsyncWinCore.Tests.csproj
```

### 4. iOS Application

```sh
# Build the Rust XCFramework + UniFFI Swift bindings and regenerate the Xcode project
./ios/scripts/build-ios-libs.sh
python3 ios/scripts/generate-xcodeproj.py
```

### 5. Android Application

```sh
# Build native arm64-v8a / x86_64 libraries + Kotlin bindings, then assemble & test
./scripts/build-android-libs.sh
cd android && ./gradlew :app:assembleDebug :app:testDebugUnitTest
```

---

## Technical Documentation

| Document | Description |
|---|---|
| [`docs/PROTOCOL.md`](docs/PROTOCOL.md) | Normative HTTP wire protocol between `sSync-client` and `sSync-server` (identical across both repositories) |
| [`docs/FORMAT.md`](docs/FORMAT.md) | Client-side cryptographic specification: key derivation, XChaCha20-Poly1305 framing, headers, chunks, and v2 extensions |
| [`docs/CLIENT_API.md`](docs/CLIENT_API.md) | Core-to-UI contract, on-device SQLCipher storage invariants, transfer policies, and CLI specification |
| [`macos/README.md`](macos/README.md) | macOS architecture, 67-method NDJSON helper RPC reference, security model, and UI testing guide |
| [`windows/README.md`](windows/README.md) | Windows dual-engine mount architecture (WinFsp Drive/Folder VFS & Cloud Files API `cldapi.dll`), security shield, and build/test guide |
| [`ios/README.md`](ios/README.md) | iOS package architecture, Zero-Plaintext container audit, physical-device Data Protection gate, and Simulator test suite |
| [`android/README.md`](android/README.md) | Android native build pipeline, transfer controls, SAF export resiliency, and viewer memory bounds |
| [`crates/ssync-cli/README.md`](crates/ssync-cli/README.md) | Detailed CLI operational guide for imports, staged restores, directory watching, and deep verification |

---

## Related Workspace & License

- **[`../server/`](../server/README.md)** — Self-hosted zero-knowledge Rust storage server, append-only journal, pack storage engine, and deployment tooling.
- **License:** [MIT License](../LICENSE)
