# ssync-mac-daemon

The helper owns a single `ssync_core::Vault` and speaks NDJSON over stdio. Pass `--state-dir DIR` to override `~/Library/Application Support/sSync`. The app must keep stdin open and continuously drain stdout, distinguishing events (no `id`) from replies. Successful creation and session-key export are secret-bearing replies: do not log them. No daemon config file, token file, key file, or plaintext staging directory is needed.

`init_vault` returns the one-time recovery key and its vault ID even when remote creation cannot be confirmed. When `unconfirmed` is true, show and preserve that pair and the warning; the daemon has not configured or unlocked the local vault. A non-null `served_vault_id` identifies a different vault, not the owner of this key.

The browse RPCs return paged nodes, thumbnails, bounded previews, and in-memory `read_file_range` results (up to 4 MiB). `server_stats` reports live authenticated server counters. Only `export_file` and `export_nodes` create plaintext destinations. `export_nodes` streams files and folders without overwriting existing entries, emits `export_progress`, and removes the current incomplete file if cancelled; completed files and directories remain. `cancel_export` accepts a job ID or cancels all exports. `set_transfer_limits` changes `upload_file` and `export_nodes` byte rates immediately, including while a transfer is in flight (0 means unlimited). Limits appear in `status` and last until the daemon exits. `set_space_reserve` lasts until the daemon exits, including across locks; pinned content is excluded from `evict_cache`. `update_connection` authenticates the existing vault before replacing its settings. Match replies by request ID: `lock` can finish before an outstanding preview, download or connection update.

Mounting starts an unprivileged NFSv3 TCP server on loopback and invokes the macOS mount helper. Each mount has new file handles and a new capability path. The mount handshake is disabled after `mount_nfs` returns. Committed content is append-only; overwrite, rename and removal are supported only in the staging overlay. The empty Spotlight marker and macOS metadata scratch files are virtual.

Staged file data is sparse and held only in RAM as authenticated 64 KiB pages, encrypted using the format crate under ephemeral keys. The overlay admits at most 4096 entries, 256 MiB of user-file staging and 8 MiB of metadata scratch (charged in whole pages). A full overlay reports `NFS3ERR_NOSPC`; use `import_folder` to stream larger files directly. Inactive entries become eligible for upload after 800 ms. A successful flush means the sealed record was acknowledged and its node is in the core index. A failed explicit lock retains unacknowledged uploads for retry. On process exit, uncommitted RAM data cannot be recovered.

From the repository root:

```sh
$HOME/.cargo/bin/cargo check --manifest-path macos/Cargo.toml --all-targets
$HOME/.cargo/bin/cargo clippy --manifest-path macos/Cargo.toml --all-targets -- -D warnings
$HOME/.cargo/bin/cargo test --manifest-path macos/Cargo.toml
```

On macOS the tests exercise the actual kernel mount, including EOF cleanup while a network request is stalled. No external sSync service or persistent mount is required. Each kernel-mount test re-runs itself in a supervised child process group under a fresh `$TMPDIR/ssync-mount-test-*` root with a 120 s hard limit. The supervisor kills only that group, force-unmounts only mounts inside that root, and removes the root after a clean pass. A failed, timed-out or unclean run fails the test and keeps the root and its `.log` for investigation. Mount failures fail; they are never skipped.
