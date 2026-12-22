//! Single- or multi-vault HTTP server. Reserve the listener first, but do not serve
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
mod devices;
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
mod quota;
mod replication;
pub mod reservations;
pub mod roots;
pub mod s3;
mod scrub;
mod store;
pub mod vault;
mod vaults;
mod watermark;
pub use readback::compare_copy;
pub use replication::{Replicate, replicate};
pub use store::{finish_restore, recover, upgrade_gc};
mod readback;
mod reply;
mod space;
mod spool;
#[cfg(test)]
mod storage_tests;
mod transport;
mod verify;
use tokio_util::sync::CancellationToken;
pub use vaults::{VaultConfig, VaultSpec, load_vaults_config};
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
    /// Refuse writes that would take `blob_bytes + log_bytes` above this.
    /// `None` and zero mean no quota.
    pub quota_bytes: Option<u64>,
    /// Device pairing, last-sync tracking and revocation (`/v1/devices`).
    pub enable_devices: bool,
    /// Serve the read-only `/v1/replication/*` surface (`--enable-replication`).
    pub enable_replication: bool,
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
    quota: Arc<quota::Quota>,
    devices: Option<Arc<devices::Devices>>,
    multivault: bool,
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
            quota: Arc::new(quota::Quota::new(config.quota_bytes)),
            devices: None,
            multivault: false,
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

    /// Always checks both credential sets, so timing does not tell them apart.
    fn authenticate(&self, token: &[u8]) -> Option<auth::Identity> {
        let fixed = self.policy.authenticate(token);
        let device = self.devices.as_ref().and_then(|d| d.authenticate(token));
        fixed.or(device)
    }
}

/// Client-certificate authentication mode when `--tls-client-ca` is configured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum TlsClientAuth {
    /// Require every TLS connection to present a valid client certificate
    /// signed by `--tls-client-ca`.
    #[default]
    Required,
    /// Request a client certificate and verify it if presented, while still
    /// allowing clients without an mTLS certificate to connect.
    Optional,
}

/// Opt-in built-in TLS / mTLS listener configuration (`rustls` + ALPN `h2` / `http/1.1`).
#[derive(Clone, Debug)]
pub struct TlsConfig {
    pub cert_file: std::path::PathBuf,
    pub key_file: std::path::PathBuf,
    pub client_ca_file: Option<std::path::PathBuf>,
    pub client_auth: TlsClientAuth,
}

/// Validated `rustls` TLS acceptor built before storage/listener binding.
#[derive(Clone)]
pub struct BuiltTlsAcceptor(tokio_rustls::TlsAcceptor);

impl TlsConfig {
    pub fn build_acceptor(&self) -> anyhow::Result<BuiltTlsAcceptor> {
        let cert_bytes = std::fs::read(&self.cert_file)
            .with_context(|| format!("cannot read TLS certificate {}", self.cert_file.display()))?;
        let mut cert_reader = std::io::Cursor::new(&cert_bytes);
        let certs: Vec<_> = rustls_pemfile::certs(&mut cert_reader)
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("invalid PEM certificate chain")?;
        if certs.is_empty() {
            bail!("no PEM certificates found in {}", self.cert_file.display());
        }

        let key_bytes = std::fs::read(&self.key_file)
            .with_context(|| format!("cannot read TLS private key {}", self.key_file.display()))?;
        let mut key_reader = std::io::Cursor::new(&key_bytes);
        let key = rustls_pemfile::private_key(&mut key_reader)
            .context("invalid PEM private key")?
            .with_context(|| format!("no PEM private key found in {}", self.key_file.display()))?;

        let builder = rustls::ServerConfig::builder();

        let mut server_cfg = if let Some(ca_path) = &self.client_ca_file {
            let ca_bytes = std::fs::read(ca_path)
                .with_context(|| format!("cannot read TLS client CA {}", ca_path.display()))?;
            let mut ca_reader = std::io::Cursor::new(&ca_bytes);
            let ca_certs: Vec<_> = rustls_pemfile::certs(&mut ca_reader)
                .collect::<std::result::Result<Vec<_>, _>>()
                .context("invalid PEM client CA certificates")?;
            if ca_certs.is_empty() {
                bail!("no PEM CA certificates found in {}", ca_path.display());
            }
            let mut roots = rustls::RootCertStore::empty();
            for c in ca_certs {
                roots
                    .add(c)
                    .context("invalid client CA certificate in trust store")?;
            }
            let verifier_builder = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots));
            let verifier = match self.client_auth {
                TlsClientAuth::Required => verifier_builder
                    .build()
                    .context("failed to build required mTLS client verifier")?,
                TlsClientAuth::Optional => verifier_builder
                    .allow_unauthenticated()
                    .build()
                    .context("failed to build optional mTLS client verifier")?,
            };
            builder
                .with_client_cert_verifier(verifier)
                .with_single_cert(certs, key)
                .context("TLS server certificate does not match private key")?
        } else {
            builder
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .context("TLS server certificate does not match private key")?
        };
        server_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(BuiltTlsAcceptor(tokio_rustls::TlsAcceptor::from(Arc::new(
            server_cfg,
        ))))
    }
}

pub struct Server {
    connection_limit: usize,
    listener: TcpListener,
    tls: Option<tokio_rustls::TlsAcceptor>,
    router: Router,
    shutdown: CancellationToken,
    audit: Option<std::sync::Arc<audit::Audit>>,
    /// The primary vault, if any, comes first.
    vaults: Vec<Hosted>,
    // ponytail: one S3 config backs up the primary vault only; named vaults
    // need their own bucket or prefix per vault before they can join.
    source: Option<s3::Source>,
    s3_backup: Option<(s3::Config, std::time::Duration)>,
}

/// What the server keeps of one vault for control and shutdown.
struct Hosted {
    data_dir: std::path::PathBuf,
    released: watch::Sender<()>,
    db_closed: db::Closed,
    policy: Policy,
    /// The live scrub engine and its data root when `--enable-scrub` is on.
    scrub: Option<control::ScrubHandle>,
    gc: Option<Arc<gc::Gc>>,
    devices: Option<Arc<devices::Devices>>,
    /// Absent on a managed store, which has no v1 state to snapshot.
    source: Option<s3::Source>,
}

/// The inputs of one vault's local control socket.
pub struct ControlTarget {
    pub data_dir: std::path::PathBuf,
    pub named: Option<Arc<NamedPolicy>>,
    pub scrub: Option<control::ScrubHandle>,
}

/// Listener-wide state shared by every vault.
struct Shared {
    ops: OpsConfig,
    parsed: Option<opsconfig::OpsFile>,
    audit: Option<Arc<audit::Audit>>,
    shutdown: CancellationToken,
    replies: reply::Budget,
    addr: SocketAddr,
    multivault: bool,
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
        let primary = (dir.as_ref().to_owned(), policy, config);
        Self::bind_vaults(Some(primary), Vec::new(), listen, ops, announce).await
    }

    /// Serve an optional primary vault at the root and each named vault at
    /// `/vaults/{id}`. Every vault has its own lock, storage and credentials.
    // ponytail: each vault has its own limiter, so request and upload caps are
    // per vault; share one keyed by (vault, slot) if a global cap is needed.
    pub async fn bind_vaults(
        primary: Option<(std::path::PathBuf, Policy, StorageConfig)>,
        named: Vec<VaultConfig>,
        listen: SocketAddr,
        ops: OpsConfig,
        announce: impl FnOnce(SocketAddr) -> io::Result<()> + Send + 'static,
    ) -> anyhow::Result<Self> {
        vaults::check(primary.as_ref().map(|p| p.0.as_path()), &named)?;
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
        let connection_limit = transport::connection_limit()?;
        let multivault = !named.is_empty();
        let mut pending: Vec<_> = named
            .into_iter()
            .map(|v| (Some(v.id), v.data_dir, v.policy, v.storage))
            .collect();
        // The primary opens last: readiness is announced by the last vault.
        pending.extend(primary.map(|(dir, policy, config)| (None, dir, policy, config)));
        for (_, dir, _, config) in &pending {
            Self::sweep_gate(dir, config)?;
        }
        let listener = TcpListener::bind(listen)
            .await
            .context("cannot bind listen address")?;
        let addr = listener.local_addr()?;
        let shared = Shared {
            ops,
            parsed,
            audit,
            shutdown: CancellationToken::new(),
            replies: Default::default(),
            addr,
            multivault,
        };
        let mut router = None;
        let mut nested = Vec::new();
        let mut vaults = Vec::new();
        let mut source = None;
        let mut announce = Some(announce);
        let count = pending.len();
        for (n, (id, dir, policy, config)) in pending.into_iter().enumerate() {
            let announce = (n + 1 == count).then(|| announce.take()).flatten();
            let (served, mut hosted) =
                Self::open_vault(dir, policy, config, &shared, announce).await?;
            match id {
                Some(id) => {
                    // A retained source would hold the directory open.
                    hosted.source = None;
                    nested.push((id, served));
                    vaults.push(hosted);
                }
                None => {
                    router = Some(served);
                    source = hosted.source.take();
                    vaults.insert(0, hosted);
                }
            }
        }
        let router = nested.into_iter().fold(
            router.unwrap_or_else(|| Router::new().fallback(http::not_found)),
            |router, (id, served)| router.nest(&format!("/vaults/{id}"), served),
        );
        Ok(Self {
            connection_limit,
            listener,
            tls: None,
            router,
            shutdown: shared.shutdown,
            audit: shared.audit,
            vaults,
            source,
            s3_backup: None,
        })
    }

    /// Returns whether the directory may arm physical GC sweep.
    fn sweep_gate(dir: &Path, config: &StorageConfig) -> anyhow::Result<bool> {
        // Hard refusal for managed/sweep enablement on raw un-upgraded v1 directories.
        // Only directories explicitly upgraded offline via `upgrade-gc` may arm
        // physical GC sweep (`--enable-gc-sweep`) alongside `--enable-gc`.
        if config.managed_store {
            bail!(
                "managed-store/sweep configuration is rejected: a v1 directory is \
                 permanently excluded from sweep"
            );
        }
        Ok(if config.enable_gc_sweep {
            if !config.enable_gc || !gc::has_upgraded_sweep_marker(dir)? {
                bail!(
                    "managed-store/sweep configuration is rejected: a v1 directory is \
                     permanently excluded from sweep (requires --enable-gc and offline `upgrade-gc`)"
                );
            }
            true
        } else {
            false
        })
    }

    async fn open_vault(
        dir: std::path::PathBuf,
        policy: Policy,
        config: StorageConfig,
        shared: &Shared,
        announce: Option<impl FnOnce(SocketAddr) -> io::Result<()> + Send + 'static>,
    ) -> anyhow::Result<(Router, Hosted)> {
        let (ops, parsed, audit) = (&shared.ops, shared.parsed, &shared.audit);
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
        let upgraded_sweep = Self::sweep_gate(&dir, &config)?;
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
        let path = dir.clone();
        let addr = shared.addr;
        let enable_devices = config.enable_devices;
        let task_epoch = epoch.clone();
        let task_writers = writers.clone();
        let (blobs, (db, db_closed), released, devices, data_root) =
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let (dir, released) = Directory::open(&path)?;
                let (index, journal) = store::start(&dir)?;
                let db = Db::open(dir.clone(), journal, task_epoch)?;
                let devices = enable_devices
                    .then(|| devices::Devices::open(dir.clone()))
                    .transpose()?;
                if let Some(announce) = announce {
                    announce(addr).context("cannot announce listening address")?;
                }
                let blobs = Blobs::new(dir.clone(), db.0.clone(), index, task_writers)?;
                Ok((blobs, db, released, devices, dir.root.clone()))
            })
            .await?
            .with_context(|| format!("data directory {}", dir.display()))?;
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
            config.managed_store || upgraded_sweep,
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
        let gc_handle = gc.clone();
        let source = Some(s3::Source::new(blobs.clone(), db.clone()));
        let mut app = App::new(
            policy.clone(),
            config,
            checkpoint,
            gc,
            active,
            blobs,
            db,
            ops.clone(),
        );
        app.devices = devices.clone();
        app.multivault = shared.multivault;
        app.shutdown = shared.shutdown.clone();
        app.replies = shared.replies.clone();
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
                shared.shutdown.clone(),
                interval,
            );
        }
        let scrub_control = ops
            .scrub
            .enabled()
            .then(|| control::ScrubHandle::new(ops.scrub.clone(), data_root.clone()));
        let hosted = Hosted {
            data_dir: dir,
            released,
            db_closed,
            policy,
            scrub: scrub_control,
            gc: Some(gc_handle),
            devices,
            source,
        };
        Ok((router, hosted))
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
            tls: None,
            router,
            shutdown,
            audit,
            vaults: vec![Hosted {
                data_dir: dir.as_ref().to_owned(),
                released,
                db_closed,
                policy,
                scrub: None,
                gc: None,
                devices: None,
                source: None,
            }],
            source: None,
            s3_backup: None,
        })
    }

    /// The scrub control handle for the local control socket when
    /// `--enable-scrub` is on; `None` (the default) keeps every scrub
    /// command answered `disabled`.
    pub fn scrub_control(&self) -> Option<control::ScrubHandle> {
        self.vaults[0].scrub.clone()
    }

    /// One local control socket target per vault, the primary first.
    pub fn control_targets(&self) -> Vec<ControlTarget> {
        self.vaults
            .iter()
            .map(|v| ControlTarget {
                data_dir: v.data_dir.clone(),
                named: v.policy.named(),
                scrub: v.scrub.clone(),
            })
            .collect()
    }

    /// The named credential registry when named mode is active. This is the
    /// reload control seam used by the SIGHUP handler; legacy mode has no
    /// hot reload and returns `None`.
    pub fn named_policy(&self) -> Option<std::sync::Arc<NamedPolicy>> {
        self.vaults[0].policy.named()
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
    /// Attach a pre-validated TLS/mTLS acceptor to this server listener.
    pub fn with_tls_acceptor(mut self, acceptor: BuiltTlsAcceptor) -> Self {
        self.tls = Some(acceptor.0);
        self
    }

    /// Build and attach a TLS/mTLS acceptor to this server listener.
    pub fn with_tls(self, tls: &TlsConfig) -> anyhow::Result<Self> {
        let acceptor = tls.build_acceptor()?;
        Ok(self.with_tls_acceptor(acceptor))
    }

    /// Override the monotonic grace window required between sealing and
    /// physically sweeping a GC plan (defaults to 14 days).
    pub fn with_gc_grace(self, grace: std::time::Duration) -> Self {
        for gc in self.vaults.iter().filter_map(|v| v.gc.as_ref()) {
            gc.set_grace(grace);
        }
        self
    }

    /// Back up to S3 in the background while serving, once per `interval`.
    pub fn with_s3_backup(mut self, config: s3::Config, interval: std::time::Duration) -> Self {
        self.s3_backup = Some((config, interval));
        self
    }

    /// Stop accepting connections when `shutdown` resolves, then drain requests.
    pub async fn serve(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        // Consumed here: a retained source would hold the directory open.
        if let (Some(source), Some((config, interval))) = (self.source, self.s3_backup) {
            tokio::spawn(s3::drive(source, config, interval, self.shutdown.clone()));
        }
        let result = transport::serve_with_tls(
            self.listener,
            self.tls,
            self.connection_limit,
            self.router,
            self.shutdown,
            shutdown,
        )
        .await;
        // Include storage jobs that outlived a disconnected request, and journal
        // close. It is safe to reopen or copy the directory on return.
        let mut closed = Ok(());
        for vault in self.vaults {
            if let Some(devices) = vault.devices {
                let _ = tokio::task::spawn_blocking(move || devices.close()).await;
            }
            vault.released.closed().await;
            closed = closed.and(vault.db_closed.await.map_err(io::Error::other));
        }
        closed?;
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

#[cfg(test)]
mod tls_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn write_pem(dir: &Path, name: &str, contents: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    #[tokio::test]
    async fn builtin_tls_and_mtls_required_vs_optional_work_over_http1() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir(&data_dir).unwrap();
        std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        // Generate a CA, server cert, and client cert via rcgen.
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();

        let server_params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        let server_key = rcgen::KeyPair::generate().unwrap();
        let server_cert = server_params
            .signed_by(&server_key, &ca_cert, &ca_key)
            .unwrap();

        let client_params = rcgen::CertificateParams::new(vec!["client.local".to_owned()]).unwrap();
        let client_key = rcgen::KeyPair::generate().unwrap();
        let client_cert = client_params
            .signed_by(&client_key, &ca_cert, &ca_key)
            .unwrap();

        let ca_pem = write_pem(tmp.path(), "ca.pem", &ca_cert.pem());
        let srv_cert_pem = write_pem(tmp.path(), "srv.crt", &server_cert.pem());
        let srv_key_pem = write_pem(tmp.path(), "srv.key", &server_key.serialize_pem());

        let token = "a".repeat(32);
        let tokens = Tokens::load(None, Some(&token)).unwrap();

        // 1. Required mTLS: unauthenticated client fails, mTLS client succeeds.
        let tls_req = TlsConfig {
            cert_file: srv_cert_pem.clone(),
            key_file: srv_key_pem.clone(),
            client_ca_file: Some(ca_pem.clone()),
            client_auth: TlsClientAuth::Required,
        };
        let srv = Server::bind(&data_dir, "127.0.0.1:0".parse().unwrap(), tokens.clone())
            .await
            .unwrap()
            .with_tls(&tls_req)
            .unwrap();
        let addr = srv.local_addr().unwrap();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(srv.serve(async {
            let _ = stop_rx.await;
        }));

        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca_cert.der().clone()).unwrap();

        let no_auth_cfg = Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots.clone())
                .with_no_client_auth(),
        );
        let mtls_cfg = Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots.clone())
                .with_client_auth_cert(
                    vec![client_cert.der().clone()],
                    rustls::pki_types::PrivateKeyDer::Pkcs8(client_key.serialize_der().into()),
                )
                .unwrap(),
        );

        let domain = rustls::pki_types::ServerName::try_from("localhost").unwrap();

        // Unauthenticated client must fail handshake or read when Required.
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let connector = tokio_rustls::TlsConnector::from(no_auth_cfg.clone());
        let unauth_ok = match connector.connect(domain.clone(), tcp).await {
            Ok(mut s) => {
                let _ = s
                    .write_all(
                        b"GET /v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let mut buf = Vec::new();
                s.read_to_end(&mut buf).await.is_ok() && buf.starts_with(b"HTTP/1.1 200")
            }
            Err(_) => false,
        };
        assert!(!unauth_ok, "Required mTLS must reject missing client cert");

        // Authenticated mTLS client succeeds with 200 OK.
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let connector = tokio_rustls::TlsConnector::from(mtls_cfg.clone());
        let mut tls_stream = connector.connect(domain.clone(), tcp).await.unwrap();
        tls_stream
            .write_all(b"GET /v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut reply = Vec::new();
        tls_stream.read_to_end(&mut reply).await.unwrap();
        assert!(
            reply.starts_with(b"HTTP/1.1 200"),
            "mTLS client expected 200, got {:?}",
            String::from_utf8_lossy(&reply)
        );

        let _ = stop_tx.send(());
        handle.await.unwrap().unwrap();

        // 2. Optional mTLS: unauthenticated client ALSO succeeds.
        let tls_opt = TlsConfig {
            cert_file: srv_cert_pem,
            key_file: srv_key_pem,
            client_ca_file: Some(ca_pem),
            client_auth: TlsClientAuth::Optional,
        };
        let srv2 = Server::bind(&data_dir, "127.0.0.1:0".parse().unwrap(), tokens)
            .await
            .unwrap()
            .with_tls(&tls_opt)
            .unwrap();
        let addr2 = srv2.local_addr().unwrap();
        let (stop_tx2, stop_rx2) = oneshot::channel::<()>();
        let handle2 = tokio::spawn(srv2.serve(async {
            let _ = stop_rx2.await;
        }));

        let tcp2 = tokio::net::TcpStream::connect(addr2).await.unwrap();
        let connector2 = tokio_rustls::TlsConnector::from(no_auth_cfg);
        let mut tls_stream2 = connector2.connect(domain, tcp2).await.unwrap();
        tls_stream2
            .write_all(b"GET /v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut reply2 = Vec::new();
        tls_stream2.read_to_end(&mut reply2).await.unwrap();
        assert!(reply2.starts_with(b"HTTP/1.1 200"));

        let _ = stop_tx2.send(());
        handle2.await.unwrap().unwrap();
    }
}
