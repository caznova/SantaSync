use clap::{Args, Parser, Subcommand};
use std::{num::NonZeroUsize, path::PathBuf};

#[derive(Parser)]
#[command(
    name = "ssync",
    version,
    about = "Import, browse and restore an encrypted sSync vault"
)]
pub struct Cli {
    /// Private state directory (default: ~/.ssync).
    #[arg(long, global = true, env = "SSYNC_STATE", value_name = "DIR")]
    pub state: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        help = "Require prior-knowledge HTTP/2 on the configured cleartext origin for sync, status, verify and import (diagnostic; no HTTP/1 fallback)"
    )]
    pub strict_h2c: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args)]
pub struct Endpoint {
    #[arg(
        long,
        value_name = "URL",
        default_value_if(
            "token_file",
            clap::builder::ArgPredicate::IsPresent,
            ssync_core::private_mtls_default_url()
        )
    )]
    pub server: String,
    #[arg(long, value_name = "FILE")]
    pub token_file: PathBuf,
    #[arg(long, default_value = "ssync", value_name = "NAME")]
    pub device_name: String,
}

impl Endpoint {
    pub fn resolved_server(&self) -> &str {
        &self.server
    }
}

#[derive(Args)]
pub struct JoinEndpoint {
    #[arg(
        long,
        value_name = "URL",
        required_unless_present = "pair",
        default_value_if(
            "token_file",
            clap::builder::ArgPredicate::IsPresent,
            ssync_core::private_mtls_default_url()
        )
    )]
    pub server: Option<String>,
    #[arg(long, value_name = "FILE", required_unless_present = "pair")]
    pub token_file: Option<PathBuf>,
    #[arg(long, default_value = "ssync", value_name = "NAME")]
    pub device_name: String,
}

#[derive(Subcommand)]
pub enum Command {
    /// Create a vault on an empty server and show its recovery key once.
    Init(Endpoint),
    /// Authenticate and attach to an existing vault.
    Join {
        #[command(flatten)]
        endpoint: JoinEndpoint,
        /// Trust this vault's checkpoint publisher for this join only.
        #[arg(long)]
        trust_checkpoint: bool,
        /// Join with a QR pairing URI (ssync://pair?u=...&c=...) instead of --token-file.
        #[arg(long, value_name = "URI", conflicts_with_all = ["server", "token_file"])]
        pair: Option<String>,
    },
    /// Import the contents of a source directory. Interrupt and rerun to resume.
    Import {
        local_dir: PathBuf,
        #[arg(long, default_value = "/", value_name = "REMOTE_DIR")]
        to: String,
        #[arg(long)]
        no_thumbs: bool,
        /// Disable adaptive Zstd on newly sealed content chunks.
        #[arg(long)]
        no_compression: bool,
        /// Reimport files whose original log record no longer authenticates.
        #[arg(long)]
        repair: bool,
        #[arg(long, default_value = "16")]
        jobs: NonZeroUsize,
        /// Experimental, off by default: send the sole small chunk of single-chunk
        /// files with POST /v1/blobs/batch when the server advertises batch_blobs.
        /// A rate refusal ends the run; other batch failures fall back to PUTs.
        #[arg(long)]
        batch_small: bool,
    },
    /// Apply new records to the local index.
    Sync {
        /// Publish a checkpoint if the advertised slot is at least 10,000 records behind.
        #[arg(long)]
        auto_checkpoint: bool,
    },
    /// List children of a folder in the local index.
    Ls {
        #[arg(
            short = 'l',
            help = "Show kind, size in bytes, Unix time in ms, and name"
        )]
        long: bool,
        #[arg(default_value = "/")]
        remote_dir: String,
    },
    /// Search indexed file and folder names.
    Find { query: String },
    /// Restore to this exact destination, without overwriting files.
    Get {
        remote_path: String,
        local_path: PathBuf,
        /// Maximum number of concurrent file downloads (1-32).
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=32))]
        jobs: u32,
        /// Re-verify and reuse completed files from this destination's staging tree.
        #[arg(long)]
        resume: bool,
    },
    /// Mirror selected local file changes into an existing vault directory once.
    SyncFolder(Folder),
    /// Poll a local folder and mirror selected changes until stopped.
    Watch {
        #[command(flatten)]
        folder: Folder,
        /// Seconds between completed scans.
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..=3600))]
        interval: u64,
    },
    /// Inspect, declare, or execute a zero-knowledge garbage collection plan.
    Gc {
        #[command(subcommand)]
        action: Option<GcAction>,
    },
    /// Mount an encrypted vault directory via FUSE (`/dev/fuse` on Linux).
    Mount {
        #[arg(default_value = "/")]
        remote_path: String,
        mountpoint: PathBuf,
        /// Mount the vault read-only.
        #[arg(long)]
        read_only: bool,
    },
    /// Publish an encrypted checkpoint after verifying the complete log.
    Checkpoint,
    /// Prune orphaned local history/source payloads, optimize FTS5, and VACUUM SQLCipher store.db.
    Compact,
    /// Authenticate and hash all live file contents, or show server scrub status.
    Scrub {
        #[arg(long)]
        status: bool,
    },
    /// Sync and check server blobs; --deep authenticates and hashes their contents.
    Verify {
        #[arg(long)]
        deep: bool,
    },
    /// Pin a file or subtree for offline use.
    Pin { remote_path: String },
    /// Remove an explicit local pin.
    Unpin { remote_path: String },
    /// Fetch outstanding pinned content.
    Pull,
    /// Show server head, indexed node counts and local storage usage.
    Status,
    /// List, pair, or revoke devices registered on the server.
    Devices {
        #[command(subcommand)]
        action: DevicesAction,
    },
    /// Change the current password (SSYNC_NEW_PASSWORD or no-echo confirmation).
    Passwd,
    /// Generate a new recovery key and invalidate the previous one.
    RotateRecoveryKey,
    /// Manage the shared vault Trash (soft-delete, restore, purge, empty).
    Trash {
        #[command(subcommand)]
        action: Option<TrashAction>,
    },
    /// Inspect file version history (including Empty-Trashed nodes) and restore to Head.
    Versions {
        #[command(subcommand)]
        action: VersionsAction,
    },
}

#[derive(Args)]
pub struct Folder {
    pub local_dir: PathBuf,
    #[arg(long, default_value = "/", value_name = "REMOTE_DIR")]
    pub to: String,
    /// Select a root-relative path or glob (repeatable); default is the whole tree.
    #[arg(long, value_name = "GLOB")]
    pub include: Vec<String>,
    /// Skip a root-relative path or glob (repeatable); exclusions win.
    #[arg(long, value_name = "GLOB")]
    pub exclude: Vec<String>,
    /// Mirror both ways: upload local edits and download remote edits.
    #[arg(long)]
    pub two_way: bool,
}

#[derive(Subcommand)]
pub enum GcAction {
    /// Show the local live catalog summary without publishing a plan.
    Preview,
    /// Sync and declare a new plan without reclaiming anything.
    Plan {
        /// Declare full `history-and-reservations` coverage (Trash + Version History + queue) for physical sweep.
        #[arg(long)]
        for_sweep: bool,
    },
    /// Display the frozen plan identity if a declaration can be retried.
    Pending,
    /// Retry exactly the identified frozen declaration.
    Retry { manifest: String, request: String },
    /// Declare (or target an existing `--plan` + `--manifest-digest`) and physically sweep unreferenced server blobs.
    Sweep {
        #[arg(long, requires = "manifest_digest")]
        plan: Option<String>,
        #[arg(long, requires = "plan")]
        manifest_digest: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum DevicesAction {
    /// List registered devices.
    Ls,
    /// Create a QR pairing URI for joining another device.
    Pair {
        /// Role granted to the joining device.
        #[arg(long, default_value = "rw", value_parser = ["rw", "ro"])]
        role: String,
        /// Pairing lifetime in seconds (60..=900).
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u32).range(60..=900))]
        ttl: u32,
        /// Name hint shown to the joining device.
        #[arg(long)]
        name: Option<String>,
    },
    /// Revoke a registered device by id.
    Revoke { device_id: String },
}

#[derive(Subcommand)]
pub enum TrashAction {
    /// List items currently in Trash.
    Ls,
    /// Move live files or folders into Trash.
    Put {
        #[arg(required = true)]
        remote_paths: Vec<String>,
    },
    /// Restore trashed items back to their original folder (by 32-hex node ID or display name).
    Restore {
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// Permanently delete selected items from Trash (by 32-hex node ID or display name).
    Rm {
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// Permanently delete all items currently in Trash.
    Empty,
}

#[derive(Subcommand)]
pub enum VersionsAction {
    /// List up to max-versions revisions of a file/folder (by remote path or 32-hex node ID).
    Ls { target: String },
    /// List permanently deleted / Empty-Trashed nodes that can be restored from version history.
    Deleted {
        /// Optional original parent directory path (e.g. /Docs).
        #[arg(long)]
        parent: Option<String>,
        /// Optional case-insensitive name filter.
        #[arg(long)]
        query: Option<String>,
    },
    /// Restore a version (version_seq) to become the new live Head.
    Restore { target: String, version_seq: u64 },
    /// Export a verified copy of a specific version without changing Head.
    Get {
        target: String,
        version_seq: u64,
        local_path: PathBuf,
    },
    /// Show or update the maximum number of versions displayed per node (1-50, default 5).
    Limit {
        #[arg(value_parser = clap::value_parser!(u32).range(1..=50))]
        max_versions: Option<u32>,
    },
}

#[cfg(test)]
mod strict_h2c_parse_tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap()
    }

    #[test]
    fn strict_h2c_parses_globally_and_preserves_import_and_defaults() {
        assert!(!parse(&["ssync", "status"]).strict_h2c);
        assert!(!parse(&["ssync", "sync"]).strict_h2c);
        assert!(!parse(&["ssync", "verify", "--deep"]).strict_h2c);
        assert!(!parse(&["ssync", "get", "/a", "/b"]).strict_h2c);
        assert!(!parse(&["ssync", "import", "/src"]).strict_h2c);

        assert!(parse(&["ssync", "import", "/src", "--strict-h2c"]).strict_h2c);
        assert!(parse(&["ssync", "--strict-h2c", "import", "/src"]).strict_h2c);

        assert!(parse(&["ssync", "--strict-h2c", "status"]).strict_h2c);
        assert!(parse(&["ssync", "status", "--strict-h2c"]).strict_h2c);

        assert!(parse(&["ssync", "--strict-h2c", "verify", "--deep"]).strict_h2c);
        assert!(parse(&["ssync", "verify", "--deep", "--strict-h2c"]).strict_h2c);

        assert!(parse(&["ssync", "--strict-h2c", "sync"]).strict_h2c);
        assert!(parse(&["ssync", "sync", "--strict-h2c"]).strict_h2c);

        assert!(parse(&["ssync", "--strict-h2c", "get", "/a", "/b"]).strict_h2c);
        assert!(parse(&["ssync", "get", "/a", "/b", "--strict-h2c"]).strict_h2c);

        assert!(
            parse(&[
                "ssync",
                "--strict-h2c",
                "init",
                "--server",
                "http://127.0.0.1:9",
                "--token-file",
                "tok",
            ])
            .strict_h2c
        );
        assert!(
            parse(&[
                "ssync",
                "join",
                "--strict-h2c",
                "--server",
                "http://127.0.0.1:9",
                "--token-file",
                "tok",
            ])
            .strict_h2c
        );
    }
}
