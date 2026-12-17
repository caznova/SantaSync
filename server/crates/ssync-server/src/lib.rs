//! Single-vault HTTP server. Reserve the listener first, but do not serve
//! until the directory is locked and recovery has finished.
#![forbid(unsafe_code)]

// Diagnostics are best effort, unlike the readiness line and command output.
macro_rules! diagnostic {
    ($($arg:tt)*) => {{
        crate::diagnostic::line(format_args!($($arg)*));
    }};
}

mod audit;
mod auth;
mod blobs;
mod checked;
mod checkpoint;
pub mod control;
mod db;
mod diagnostic;
mod directory;
mod error;
mod gc;
mod gc_budget;
mod gc_inventory;
mod http;
mod journal;
mod limits;
pub mod managed;
mod opsconfig;
#[cfg(feature = "s1-overlap-diag")]
mod overlap_diag;
mod ownership;
mod packfile;
pub mod reservations;
pub mod roots;
mod scrub;
mod store;
pub mod vault;
mod watermark;
pub use readback::compare_copy;
pub use store::{finish_restore, recover};
mod readback;
mod reply;
mod space;
mod spool;
#[cfg(test)]
mod storage_tests;
mod transport;
mod verify;
use tokio_util::sync::CancellationToken;
pub use verify::{verify, verify_with_options};

use anyhow::{Context, bail};
use axum::Router;
use std::{future::Future, io, net::SocketAddr, path::Path, sync::Arc};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, oneshot, watch},
};

pub use auth::{NamedPolicy, Policy, ReloadOutcome, ReloadRefusal, Tokens};
use blobs::Blobs;
use db::Db;
use directory::Directory;
use error::{Error, Result};

/// Opt-in server operations configuration. Every field defaults to off, so a
/// default startup behaves byte for byte like the legacy server.
#[derive(Clone, Default)]
pub struct OpsConfig {
    /// Startup ops tuning file (`[limits]`, ≤16 KiB). Parsed and validated
    /// at startup whenever present, even with limits off: a bad file fails
    /// startup instead of silently disabling a cap.
    pub ops_config_file: Option<std::path::PathBuf>,
    /// Turn on request-rate, denial-budget and in-flight-upload admission
    /// (`--enable-limits`). Without the tuning file the documented defaults
    /// apply. Off by default; when off the server never throttles.
    pub enable_limits: bool,
    /// Emit redacted `ssync.audit.v1` newline JSON on stderr
    /// (`--audit-json`). Best effort: it never blocks a commit or changes a
    /// reply. Off by default.
    pub audit_json: bool,
    /// Extend authenticated `GET /v1/stats` with the `ops` snapshot object
    /// and public `GET /v1/health` with a `live` field (`--ops-stats`), both
    /// sent with `Cache-Control: no-store`. Off by default: the bodies stay
    /// byte-for-byte identical to legacy.
    pub ops_stats: bool,
    /// Run the opt-in bounded live integrity engine (`--enable-scrub`): a
    /// non-mutating incremental walk of the blob namespace and committed
    /// journal prefix in bounded slices, driven by local control commands
    /// and, when the ops tuning file sets `[scrub] scrub_interval_seconds`,
    /// a periodic driver that emits sanitized audit summaries. Off by
    /// default: the engine is constructed disabled, `scrub_enabled` reports
    /// that statically, control commands answer `disabled` and no slice or
    /// startup scan ever runs.
    pub enable_scrub: bool,
}

/// Runtime operations state shared with request handlers.
#[derive(Clone)]
pub(crate) struct Ops {
    /// Admission limiter when `enable_limits` is on.
    pub(crate) limiter: Option<std::sync::Arc<limits::Limiter>>,
    /// Redacted audit sink when `audit_json` is on.
    pub(crate) audit: Option<std::sync::Arc<audit::Audit>>,
    /// Extended stats/health opt-in (`ops_stats`).
    pub(crate) stats_extended: bool,
    /// Disk-low watermark when telemetry observers are on and the threshold
    /// is nonzero.
    pub(crate) watermark: Option<std::sync::Arc<watermark::Watermark>>,
    /// Bounded non-mutating scrub engine. Its control surface is the local
    /// `scrub start|next|cancel|status` control commands; when a periodic
    /// interval is configured, slices also run automatically and emit
    /// sanitized audit summaries.
    pub(crate) scrub: std::sync::Arc<scrub::Scrub>,
}

impl Ops {
    /// Best-effort disk watermark observation: samples when due, emits state
    /// transitions and low reminders (typed audit events when audit is on,
    /// otherwise a fixed diagnostic without paths or capacity figures).
    /// Returns the snapshot for the extended stats object. Warning samples
    /// are never admission data.
    pub(crate) fn observe_disk(&self) -> Option<watermark::Snapshot> {
        let wm = self.watermark.as_ref()?;
        let snap = wm.observe();
        if let Some(from) = snap.transition_from {
            self.disk_event(&format!(
                "disk warning: state {} -> {}",
                from.name(),
                snap.state.name()
            ));
        }
        if snap.reminder {
            self.disk_event(&format!("disk warning: still {}", snap.state.name()));
        }
        Some(snap)
    }

    fn disk_event(&self, message: &str) {
        if let Some(a) = &self.audit {
            a.disk(message);
        } else {
            eprintln!("{message}");
        }
    }
}

/// Opt-in storage extension configuration. Every field defaults to off,
/// preserving the append-only v1 behavior byte for byte.
///
/// `enable_gc_sweep` and `managed_store` are rejected at startup: the storage
/// roadmap permanently excludes v1 directories from sweep, and a managed
/// store is a separate new-from-empty format rather than a flag: only the
/// explicit `init-managed` subcommand creates one (format marker only), and
/// only the separate opt-in managed startup (`bind_managed`, the
/// `--enable-managed` flag) serves it; `bind_with_config` never does and
/// refuses any configuration that would arm sweep on a v1 vault.
#[derive(Clone, Default)]
pub struct StorageConfig {
    pub enable_checkpoint: bool,
    pub checkpoint_publishers: Option<Tokens>,
    pub enable_gc: bool,
    pub enable_gc_sweep: bool,
    pub managed_store: bool,
    pub gc_operators: Option<Tokens>,
}

#[derive(Clone)]
struct App {
    policy: Policy,
    config: StorageConfig,
    checkpoint: Arc<checkpoint::CheckpointStore>,
    gc: Arc<gc::Gc>,
    active: Arc<gc::ActiveUploads>,
    shutdown: CancellationToken,
    blobs: Arc<Blobs>,
    db: Db,
    json_parsers: Arc<Semaphore>,
    replies: reply::Budget,
    ops: Arc<Ops>,
}

impl App {
    #[allow(clippy::too_many_arguments)] // construction-time wiring, not a call convention
    fn new(
        policy: Policy,
        config: StorageConfig,
        checkpoint: Arc<checkpoint::CheckpointStore>,
        gc: Arc<gc::Gc>,
        active: Arc<gc::ActiveUploads>,
        blobs: Arc<Blobs>,
        db: Db,
        ops: Arc<Ops>,
    ) -> Self {
        Self {
            policy,
            config,
            checkpoint,
            gc,
            active,
            shutdown: CancellationToken::new(),
            blobs,
            db,
            json_parsers: Arc::new(Semaphore::new(8)),
            replies: Default::default(),
            ops,
        }
    }
}

pub struct Server {
    connection_limit: usize,
    listener: TcpListener,
    router: Router,
    shutdown: CancellationToken,
    released: watch::Sender<()>,
    db_closed: db::Closed,
    policy: Policy,
    audit: Option<std::sync::Arc<audit::Audit>>,
    /// The live scrub engine and its data root when `--enable-scrub` is on.
    scrub_control: Option<control::ScrubHandle>,
}

impl Server {
    pub async fn bind(
        dir: impl AsRef<Path>,
        listen: SocketAddr,
        tokens: Tokens,
    ) -> anyhow::Result<Self> {
        Self::bind_announcing(dir, listen, tokens, |_| Ok(())).await
    }

    /// The readiness notification is the last fallible startup operation.
    pub async fn bind_announcing(
        dir: impl AsRef<Path>,
        listen: SocketAddr,
        tokens: Tokens,
        announce: impl FnOnce(SocketAddr) -> io::Result<()> + Send + 'static,
    ) -> anyhow::Result<Self> {
        Self::bind_with_config(dir, listen, tokens, StorageConfig::default(), announce).await
    }

    /// Bind with opt-in storage extension configuration.
    pub async fn bind_with_config(
        dir: impl AsRef<Path>,
        listen: SocketAddr,
        tokens: Tokens,
        config: StorageConfig,
        announce: impl FnOnce(SocketAddr) -> io::Result<()> + Send + 'static,
    ) -> anyhow::Result<Self> {
        Self::bind_with_ops(
            dir,
            listen,
            tokens.into(),
            config,
            OpsConfig::default(),
            announce,
        )
        .await
    }

    /// Bind with legacy or named credentials plus opt-in operations features.
    pub async fn bind_with_ops(
        dir: impl AsRef<Path>,
        listen: SocketAddr,
        policy: Policy,
        config: StorageConfig,
        ops: OpsConfig,
        announce: impl FnOnce(SocketAddr) -> io::Result<()> + Send + 'static,
    ) -> anyhow::Result<Self> {
        // Resolve ops tuning before storage setup so a bad file fails
        // startup without touching the data directory.
        let parsed = match ops.ops_config_file.as_deref() {
            Some(p) => Some(opsconfig::load_ops_config(p).map_err(anyhow::Error::msg)?),
            None => None,
        };
        let audit = if ops.audit_json {
            Some(std::sync::Arc::new(audit::Audit::start(Box::new(
                audit::StderrSink,
            ))))
        } else {
            None
        };
        let limiter = if ops.enable_limits {
            // Legacy mode coalesces every caller into the single configured
            // token's bucket; its unique-credential count is 1 ≤ 256, so the
            // roadmap bound holds by construction.
            Some(limits::Limiter::new(
                parsed.and_then(|f| f.limits).unwrap_or_default(),
            ))
        } else {
            None
        };
        let connection_limit = transport::connection_limit()?;
        // Hard refusal for managed/sweep enablement: reopening the same
        // already-used v1 directory with managed-store flags does not create a
        // managed format and must never expose sweep semantics (audit 3).
        if config.enable_gc_sweep || config.managed_store {
            bail!(
                "managed-store/sweep configuration is rejected: a v1 directory is \
                 permanently excluded from sweep"
            );
        }
        // One mutation epoch shared by the journal worker, the blob store
        // and the GC engine: every commit-order bump (append, vault
        // replacement, checkpoint publish, blob publish, damage mark) must be
        // observed by GC plan decisions, or a plan can freeze over a store
        // that already moved. Two epochs would invalidate nothing.
        let epoch = Arc::new(gc::Epoch::default());
        // One in-flight writer bracket shared by the blob store (which enters
        // it across every publish/damage mutation turn) and the GC engine
        // (which refuses capture/freeze/sweep on it): the epoch alone cannot
        // fence a turn between its bump and its namespace effect (gate M04).
        let writers = Arc::new(gc::Writers::default());
        let listener = TcpListener::bind(listen)
            .await
            .context("cannot bind listen address")?;
        let addr = listener.local_addr()?;
        let path = dir.as_ref().to_owned();
        let task_epoch = epoch.clone();
        let task_writers = writers.clone();
        let (blobs, (db, db_closed), released, data_root) =
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let (dir, released) = Directory::open(&path)?;
                let (index, journal) = store::start(&dir)?;
                let db = Db::open(dir.clone(), journal, task_epoch)?;
                announce(addr).context("cannot announce listening address")?;
                let blobs = Blobs::new(dir.clone(), db.0.clone(), index, task_writers)?;
                Ok((blobs, db, released, dir.root.clone()))
            })
            .await?
            .with_context(|| format!("data directory {}", dir.as_ref().display()))?;
        // The disk watermark needs an observer (audit or extended stats);
        // without one the threshold — configured or default — has no effect.
        let watermark = if ops.audit_json || ops.ops_stats {
            let warning = parsed
                .map_or(opsconfig::Disk::default(), |f| f.disk)
                .warning_bytes;
            Some(std::sync::Arc::new(watermark::Watermark::new(
                opsconfig::Disk {
                    warning_bytes: warning,
                },
                Box::new(watermark::FsSampler {
                    journal: data_root.join("journal"),
                    blobs: data_root.join("blobs"),
                }),
            )))
        } else {
            None
        };
        let ops = Arc::new(Ops {
            limiter,
            audit: audit.clone(),
            stats_extended: ops.ops_stats,
            watermark,
            // The engine is dormant unless explicitly enabled: with the
            // default configuration no slice, startup scan or periodic
            // driver ever runs.
            scrub: std::sync::Arc::new(
                scrub::Scrub::new(
                    ops.enable_scrub,
                    parsed.map_or(0, |f| f.scrub.interval_seconds),
                )
                .with_packs(blobs.packs()),
            ),
        });
        let gc = Arc::new(gc::Gc::open(
            config.enable_gc,
            config.enable_gc_sweep,
            config.managed_store,
            epoch.clone(),
            writers,
            config.enable_gc.then(|| data_root.join("gc")),
        )?);
        let checkpoint = if config.enable_checkpoint {
            Arc::new(checkpoint::CheckpointStore::open(
                data_root.join("checkpoints"),
            )?)
        } else {
            Arc::new(checkpoint::CheckpointStore::disabled())
        };
        let active = Arc::new(gc::ActiveUploads::default());
        let app = App::new(
            policy.clone(),
            config,
            checkpoint,
            gc,
            active,
            blobs,
            db,
            ops.clone(),
        );
        let shutdown = app.shutdown.clone();
        let router = http::router(app);
        // Periodic scrub driver: only when the engine is enabled and a
        // nonzero interval is configured. The first slice runs after one
        // full interval (no startup scan); every slice is bounded and its
        // sanitized summary is a best-effort audit event. The driver stops
        // when the shutdown token is cancelled (serve drains it).
        if let Some(interval) = ops.scrub.interval() {
            spawn_scrub_driver(
                ops.scrub.clone(),
                data_root.clone(),
                audit.clone(),
                shutdown.clone(),
                interval,
            );
        }
        let scrub_control = ops
            .scrub
            .enabled()
            .then(|| control::ScrubHandle::new(ops.scrub.clone(), data_root.clone()));
        Ok(Self {
            connection_limit,
            listener,
            router,
            shutdown,
            released,
            db_closed,
            policy,
            audit,
            scrub_control,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Bind a managed-format store and serve the managed reservation
    /// routes (§11 of the protocol) plus `GET /v1/health`.
    ///
    /// This is the only way a server of this build opens a managed
    /// directory, and it is strictly opt-in: a version 1 vault — and any
    /// other directory that [`crate::managed::validate`] refuses — is never
    /// bound, read or modified. The managed router mounts no v1 route:
    /// blobs, vault, log, checkpoint and GC plans exist only on a v1
    /// server, and a managed server serves no legacy namespace at all.
    /// Authorization is the same bearer/role model as every other route;
    /// every durability, fencing, lease/grace and cap decision is the
    /// reservations module's own.
    ///
    /// The managed store has no journal: `GET /v1/stats` and the disk
    /// watermark do not exist on this surface, and the scrub engine is
    /// never armed here.
    pub async fn bind_managed(
        dir: impl AsRef<Path>,
        listen: SocketAddr,
        policy: Policy,
        announce: impl FnOnce(SocketAddr) -> io::Result<()> + Send + 'static,
    ) -> anyhow::Result<Self> {
        Self::bind_managed_with_ops(dir, listen, policy, OpsConfig::default(), announce).await
    }

    /// Bind a managed-format store with opt-in operations features
    /// (limits admission and the audit stream apply to the managed routes
    /// exactly as they do to the v1 routes).
    pub async fn bind_managed_with_ops(
        dir: impl AsRef<Path>,
        listen: SocketAddr,
        policy: Policy,
        ops: OpsConfig,
        announce: impl FnOnce(SocketAddr) -> io::Result<()> + Send + 'static,
    ) -> anyhow::Result<Self> {
        // Resolve ops tuning before storage setup so a bad file fails
        // startup without touching the data directory (same order as the
        // v1 bind).
        let parsed = match ops.ops_config_file.as_deref() {
            Some(p) => Some(opsconfig::load_ops_config(p).map_err(anyhow::Error::msg)?),
            None => None,
        };
        let audit = if ops.audit_json {
            Some(std::sync::Arc::new(audit::Audit::start(Box::new(
                audit::StderrSink,
            ))))
        } else {
            None
        };
        let limiter = if ops.enable_limits {
            Some(limits::Limiter::new(
                parsed.and_then(|f| f.limits).unwrap_or_default(),
            ))
        } else {
            None
        };
        let connection_limit = transport::connection_limit()?;
        // The store must be a managed-format directory. Opening the vault
        // validates the marker, creates the managed sub-directories lazily,
        // loads every durable record, entry and root, and reconciles the
        // committed history against the ledger; any refusal fails the bind
        // before a listener exists.
        let vault = crate::vault::Vault::open_with_clock(
            dir.as_ref(),
            Arc::new(crate::reservations::SystemClock::new()),
        )
        .map_err(|e| {
            anyhow::Error::msg(format!("managed store {}: {e}", dir.as_ref().display()))
        })?;
        let listener = TcpListener::bind(listen)
            .await
            .context("cannot bind listen address")?;
        let addr = listener.local_addr()?;
        announce(addr).context("cannot announce listening address")?;
        // No journal and no v1 blob namespace: the disk watermark has
        // nothing to sample, the scrub engine has nothing to walk, and
        // there is no stats surface.
        let ops = Arc::new(Ops {
            limiter,
            audit: audit.clone(),
            stats_extended: ops.ops_stats,
            watermark: None,
            scrub: Arc::new(scrub::Scrub::new(false, 0)),
        });
        let app = http::ManagedApp {
            policy: policy.clone(),
            ops,
            vault,
            replies: reply::Budget::default(),
        };
        let router = http::managed_router(app);
        let shutdown = CancellationToken::new();
        // A managed store holds no storage tasks and no journal close:
        // the drain waits in `serve` resolve immediately.
        let (released, _released_closed) = watch::channel(());
        drop(_released_closed);
        let (closed_tx, db_closed) = oneshot::channel();
        let _ = closed_tx.send(());
        Ok(Self {
            connection_limit,
            listener,
            router,
            shutdown,
            released,
            db_closed,
            policy,
            audit,
            scrub_control: None,
        })
    }

    /// The scrub control handle for the local control socket when
    /// `--enable-scrub` is on; `None` (the default) keeps every scrub
    /// command answered `disabled`.
    pub fn scrub_control(&self) -> Option<control::ScrubHandle> {
        self.scrub_control.clone()
    }

    /// The named credential registry when named mode is active. This is the
    /// reload control seam used by the SIGHUP handler; legacy mode has no
    /// hot reload and returns `None`.
    pub fn named_policy(&self) -> Option<std::sync::Arc<NamedPolicy>> {
        match &self.policy {
            Policy::Named(n) => Some(n.clone()),
            Policy::Legacy(_) => None,
        }
    }

    /// Audit emission for reload outcomes, usable from the signal loop after
    /// `serve` consumes the server. A no-op when `--audit-json` is off.
    pub fn reload_auditor(&self) -> ReloadAudit {
        ReloadAudit {
            inner: self.audit.clone(),
        }
    }
}

/// Public handle that records reload accepted/rejected/drained events in the
/// redacted audit stream without exposing the sink itself.
#[derive(Clone)]
pub struct ReloadAudit {
    inner: Option<std::sync::Arc<audit::Audit>>,
}

impl ReloadAudit {
    pub fn noop() -> Self {
        Self { inner: None }
    }
    pub fn applied(&self, outcome: &ReloadOutcome) {
        if let Some(a) = &self.inner {
            match outcome {
                ReloadOutcome::Applied { revision, draining } => {
                    a.reload("accepted", Some(*revision));
                    if *draining {
                        a.reload("drained", Some(*revision));
                    }
                }
                ReloadOutcome::Idempotent { revision } => {
                    a.reload("accepted", Some(*revision));
                }
            }
        }
    }

    pub fn refused(&self) {
        if let Some(a) = &self.inner {
            // Refusal details stay out of the audit stream.
            a.reload("rejected", None);
        }
    }
}

impl Server {
    /// Stop accepting connections when `shutdown` resolves, then drain requests.
    pub async fn serve(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        let result = transport::serve(
            self.listener,
            self.connection_limit,
            self.router,
            self.shutdown,
            shutdown,
        )
        .await;
        // Include storage jobs that outlived a disconnected request, and journal
        // close. It is safe to reopen or copy the directory on return.
        self.released.closed().await;
        self.db_closed.await.map_err(io::Error::other)?;
        #[cfg(feature = "s1-overlap-diag")]
        overlap_diag::finish();
        diagnostic::finish().await;
        result
    }
}

// A cancelled handler must not detach a not-yet-started storage job. Tokio
// cannot abort a running blocking closure; it retains its directory lease.
fn storage_job<T: Send + 'static>(
    op: impl FnOnce() -> T + Send + 'static,
) -> tokio_util::task::AbortOnDropHandle<T> {
    tokio_util::task::AbortOnDropHandle::new(tokio::task::spawn_blocking(op))
}

/// The opt-in periodic scrub driver: one bounded slice per interval, always
/// off unless the engine was enabled with a nonzero `[scrub]` interval.
/// Slice summaries are sanitized audit events (counts, never IDs or paths);
/// emission is best effort and never blocks the walk.
fn spawn_scrub_driver(
    engine: std::sync::Arc<scrub::Scrub>,
    root: std::path::PathBuf,
    audit: Option<std::sync::Arc<audit::Audit>>,
    shutdown: CancellationToken,
    interval: std::time::Duration,
) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await; // interval() fires immediately; skip that tick.
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    engine.drain();
                    break;
                }
                _ = ticker.tick() => {
                    let task_engine = engine.clone();
                    let task_root = root.clone();
                    let slice = tokio::task::spawn_blocking(move || {
                        task_engine.periodic_slice(&task_root)
                    })
                    .await
                    .unwrap_or(scrub::Slice {
                        state: scrub::SliceState::Error,
                        counts: scrub::Counts::default(),
                        cumulative: scrub::Counts::default(),
                    });
                    engine.record_cycle(slice.state, slice.cumulative);
                    if let Some(a) = &audit {
                        let c = &slice.cumulative;
                        a.scrub_summary(
                            slice.state.name(),
                            c.entries_examined,
                            c.objects_checked,
                            c.bytes_read,
                            c.problems,
                            c.unstable,
                        );
                    }
                }
            }
        }
    });
}

fn parse_id<const N: usize>(s: &str) -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    if s.bytes().any(|c| c.is_ascii_uppercase()) || hex::decode_to_slice(s, &mut bytes).is_err() {
        Err(Error::Bad("Invalid lowercase hex ID"))
    } else {
        Ok(bytes)
    }
}
