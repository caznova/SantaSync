# sSync for Windows (`windows/`)

Native **Windows 10 / 11** desktop client (`SsyncWinApp`, .NET 10 WPF Fluent + System Tray) and Rust background helper (`ssync-win-daemon`), communicating over a private line-delimited JSON (`NDJSON`) stdio channel with zero plaintext catalog or credential persistence at rest.

---

## Workspace Layout

```text
windows/
├── Cargo.toml                  # Independent Rust workspace (`daemon`, `platform`, `tests`)
├── daemon/                     # `ssync-win-daemon` — NDJSON RPC helper, WinFsp VFS & CfApi sync-root
│   └── src/
│       ├── main.rs             # Owner-only state setup, single-instance lock, stdio NDJSON loop
│       ├── rpc.rs              # Session lifecycle, mount/unmount dispatch, long-poll & sync tick
│       ├── rpc/                # Browse, history/trash, durable transfers, maintenance & sync_folders
│       ├── vfs.rs              # Portable virtual filesystem semantics, filename/ADS policy & flush lane
│       ├── overlay.rs          # Bounded write-staging overlay & 800 ms idle auto-flush tracking
│       ├── winfsp.rs           # Dynamic `winfsp-{x64,a64}.dll` loader & NTSTATUS callback bridge
│       ├── winfsp_abi.rs       # Exact 64-bit ABI structs matching WinFsp `fsctl.h` / `winfsp.h`
│       ├── cfapi.rs            # Dynamic `%SystemRoot%\System32\cldapi.dll` Cloud Files sync-root
│       └── cfapi_abi.rs        # Cloud Files API registration, placeholder & range-hydration structs
├── platform/                   # `ssync-win-platform` — VirtualLock secret memory & owner-only Win32 ACLs
├── tests/                      # `ssync-win-audit` — fail-closed integration & security audit harness
└── SsyncWinApp/                # .NET 10 WPF Fluent UI (`SsyncWinApp`) & core ViewModel/RPC library (`SsyncWinCore`)
```

---

## Windows Drive & Folder Mount Architecture

`ssync-win-daemon` and `SsyncWinCore` (`MountMode { Drive, Folder, CloudFiles }`) implement **two virtual filesystem backends** exposing three mount modes (`"drive"`, `"folder"`, and `"cfapi"`). Neither backend is linked statically at startup, so the Vault Browser, Two-Way Continuous Folder Sync, media streaming, and transfers operate even on machines without optional filesystem drivers.

### 1. WinFsp Virtual Drive & Folder Mount (`mount_mode: "drive"` | `"folder"`)

Provides a full **read/write** virtual filesystem in Windows Explorer — mounted either as a drive letter (default `S:`) or at a non-existent local folder path (for example, `C:\Users\<user>\Ssync`).

- **Mount-Time Dynamic Loading (`winfsp.rs`):** Resolves `InstallDir` from `HKLM\SOFTWARE\WinFsp` (checking both 64-bit and WOW64 registry views), validates a traversal-free drive-qualified path, and loads `bin\winfsp-x64.dll` (or `winfsp-a64.dll` on ARM64) via `LoadLibraryExW` with `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32`.
- **Authenticated Reads & Bounded Write Overlay (`vfs.rs`, `overlay.rs`):**
  - Clean reads stream decrypted byte ranges directly from `Vault::open_file`.
  - File creates, writes, truncates, renames, moves, and deletes (soft-deleted into Vault Trash) are tracked in a bounded staging overlay (`overlay::MAX_BYTES`) and committed upstream by an asynchronous **800 ms idle auto-flush** worker (`spawn_flush`) or on explicit `flush_uploads`.
  - **Safe Unmount Fence (`unmount_vfs`):** Unmounting flushes all dirty overlay entries first and refuses teardown (`Conflict("staged data remains")`) if any staged write cannot be durably uploaded, preventing silent data loss. Locking or emergency shutdown tears down the mount immediately and zeroes all in-memory buffers.
- **Explorer & Security Hardening:**
  - **Owner-Only SDDL DACL:** Every volume and node reports `O:<sid>G:<sid>D:P(A;;FA;;;<sid>)` (`sddl_user_only`), restricting access strictly to the current Windows user SID.
  - **No Search Indexing Leakage:** Nodes set `FILE_ATTRIBUTE_NOT_CONTENT_INDEXED` (`0x2000`) so Windows Search / Cortana / Recall indexers do not scrape decrypted content.
  - **Hostile & Junk Name Filtering (`vfs::blocked`):** Rejects Windows Explorer metadata noise (`thumbs.db`, `ehthumbs.db`, `desktop.ini`, `$recycle.bin`, `system volume information`), DOS reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`), NTFS Alternate Data Streams (`file:Zone.Identifier`), trailing dots/spaces, control characters, and components exceeding 255 UTF-16 code units. `/.ssync-trash` is reserved at the vault root.

### 2. Native Windows Cloud Files API Sync-Root (`mount_mode: "cfapi"`)

Provides a **driver-free** on-demand Windows Explorer Cloud Drive (`CloudFilesMount` in `cfapi.rs` / `MountMode.CloudFiles` in `SsyncWinCore`) using the built-in Windows 10/11 Cloud Files filter (`cldapi.dll`), requiring **no WinFsp installation**.

- **DLL-Planting-Safe System Loader:** Loads `cldapi.dll` strictly from `%SystemRoot%\System32` via `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)`.
- **Lazy Partial Placeholders (`CF_POPULATION_POLICY_PARTIAL`):** Registers a per-session sync root (`CfRegisterSyncRoot` + `CfConnectSyncRoot`, default `%USERPROFILE%\sSync`) with `CF_HYDRATION_POLICY_FULL`, `CF_INSYNC_POLICY_TRACK_ALL`, and `CF_HARDLINK_POLICY_NONE`. Directory entries are populated lazily only when a folder is opened in Explorer (`CF_CALLBACK_TYPE_FETCH_PLACEHOLDERS`), keeping mount startup instant even on 100k+ file vaults.
- **Zero-Plaintext-Temp Streaming Hydration:** Opening a placeholder triggers `CF_CALLBACK_TYPE_FETCH_DATA`, which decrypts the requested byte range in memory via `Vault::open_file` and feeds 64 KiB chunks directly into `CfExecute(CF_OPERATION_TYPE_TRANSFER_DATA)` (honoring `CF_CALLBACK_TYPE_CANCEL_FETCH_DATA` on abort) without writing temporary staging files.
- **Clean Session Teardown:** Unmounting or locking the vault disconnects the callback table (`CfDisconnectSyncRoot`) and unregisters the sync root (`CfUnregisterSyncRoot`).

### UI & RPC Summary

| Mode | Wire `mount_mode` | `SsyncWinCore` Enum | Driver Requirement | Capabilities |
|---|---|---|---|---|
| **Virtual Drive Letter** (`S:`) | `"drive"` | `MountMode.Drive` | Optional [WinFsp](https://winfsp.dev/) | Read/write VFS, overlay staging, 800 ms auto-flush (selectable in `SsyncWinApp` Settings) |
| **Local Folder Mount** (`C:\...\Ssync`) | `"folder"` | `MountMode.Folder` | Optional [WinFsp](https://winfsp.dev/) | Read/write VFS at folder path, overlay staging, 800 ms auto-flush (selectable in `SsyncWinApp` Settings) |
| **Cloud Files Sync-Root** (`%USERPROFILE%\sSync`) | `"cfapi"` | `MountMode.CloudFiles` | Built-in Windows `cldapi.dll` | Driver-free Explorer placeholders & on-demand streaming hydration (`DaemonClient.MountCloudFilesAsync` / RPC `mount`) |

---

## Desktop Security, Sync & Multi-Device Features

- **Biometric Session Unlock:** Optional Windows Hello (`UserConsentVerifier`) gating DPAPI-wrapped session keys (`DpapiSessionKeyStore`), plus fail-closed `LockedMark` enforcement on *Lock & Require Password* and automatic lock on sleep, screen lock, or idle timeout (`5 / 15 / 30 / 60 min`).
- **Capture & Clipboard Shield:** Applies `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` across app windows to block screen capture, screen sharing, and Windows Recall snapshots, and tags copied recovery keys as concealed clipboard items with automatic timed clearing.
- **RAM-Only Media Previews:** Images, text, PDFs, and Media Foundation `IMFByteStream` (`VaultRangeStream`) audio/video streams decrypt byte ranges directly in memory and wipe buffers synchronously on lock.
- **Two-Way Continuous Folder Sync:** Persistent bi-directional `Local ↔ Vault` folder pairs (`sync_folders.rs`, Settings → *Two-Way Folder Sync*) with `.ssyncignore` rules, soft-delete into Vault Trash, and `.conflict-<device>-<timestamp>` preservation.
- **QR Device Pairing, Last Sync Time & Quota Telemetry:** Pair via `ssync://pair?...` URI or generate a live QR code in Settings, view all connected devices with **Last Sync Time** and one-click revocation, and monitor server-enforced per-vault storage quotas.

---

## Build & Test

```powershell
# 1. Build the Rust daemon and run workspace + contract tests
cargo build --release --manifest-path windows/Cargo.toml -p ssync-win-daemon
cargo test --manifest-path windows/Cargo.toml --workspace

# 2. Build the .NET 10 WPF Fluent app and run SsyncWinCore unit tests
dotnet build -c Release windows/SsyncWinApp/SsyncWinApp.sln
dotnet test windows/SsyncWinApp/tests/SsyncWinCore.Tests/SsyncWinCore.Tests.csproj
```
