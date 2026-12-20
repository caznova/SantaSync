#![forbid(unsafe_code)]

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use ssync_server::{
    NamedPolicy, OpsConfig, Policy, Server, StorageConfig, TlsClientAuth, TlsConfig, Tokens,
};
use std::{
    env,
    io::{self, Write},
    net::SocketAddr,
    path::PathBuf,
    process::ExitCode,
};
use tokio::signal::unix::{SignalKind, signal};

#[derive(Parser)]
#[command(
    version,
    about = "Single-vault sSync server",
    subcommand_negates_reqs = true
)]
struct Options {
    #[command(subcommand)]
    command: Option<Command>,
    #[arg(long, env = "SSYNC_DATA_DIR", required = true)]
    data_dir: Option<PathBuf>,
    #[arg(long, env = "SSYNC_LISTEN", default_value = "127.0.0.1:8787")]
    listen: SocketAddr,
    #[arg(long, env = "SSYNC_TOKENS_FILE")]
    tokens_file: Option<PathBuf>,
    #[arg(long, env = "SSYNC_NAMED_TOKENS_FILE")]
    named_tokens_file: Option<PathBuf>,
    #[arg(long, env = "SSYNC_ENABLE_CHECKPOINT")]
    enable_checkpoint: bool,
    #[arg(long, env = "SSYNC_CHECKPOINT_PUBLISHERS_FILE")]
    checkpoint_publishers_file: Option<PathBuf>,
    #[arg(long, env = "SSYNC_ENABLE_GC")]
    enable_gc: bool,
    #[arg(long, env = "SSYNC_ENABLE_GC_SWEEP")]
    enable_gc_sweep: bool,
    /// Optional override (in seconds) for the post-seal GC sweep grace period (default: 1209600 = 14 days).
    #[arg(long, env = "SSYNC_GC_GRACE_SECONDS")]
    gc_grace_seconds: Option<u64>,
    #[arg(long, env = "SSYNC_MANAGED_STORE")]
    managed_store: bool,
    /// Serve a managed-format store (created with `init-managed`): mounts
    /// only the managed reservation routes (protocol §11) plus
    /// `GET /v1/health`. Exclusive with every v1 storage extension.
    #[arg(long, env = "SSYNC_ENABLE_MANAGED")]
    enable_managed: bool,
    #[arg(long, env = "SSYNC_GC_OPERATORS_FILE")]
    gc_operators_file: Option<PathBuf>,
    #[arg(long, env = "SSYNC_ENABLE_LIMITS")]
    enable_limits: bool,
    #[arg(long, env = "SSYNC_AUDIT_JSON")]
    audit_json: bool,
    #[arg(long, env = "SSYNC_OPS_STATS")]
    ops_stats: bool,
    /// Run the bounded live integrity engine (`--enable-scrub`). Periodic
    /// pacing comes from the ops tuning file's `[scrub]` table; without it,
    /// only local control commands drive slices. Off by default.
    #[arg(long, env = "SSYNC_ENABLE_SCRUB")]
    enable_scrub: bool,
    #[arg(long, env = "SSYNC_OPS_CONFIG")]
    ops_config_file: Option<PathBuf>,
    /// Optional PEM certificate chain for built-in TLS (`rustls` + ALPN `h2`/`http/1.1`).
    #[arg(long, env = "SSYNC_TLS_CERT")]
    tls_cert: Option<PathBuf>,
    /// Optional PEM private key for built-in TLS (required with `--tls-cert`).
    #[arg(long, env = "SSYNC_TLS_KEY")]
    tls_key: Option<PathBuf>,
    /// Optional PEM CA bundle for client-certificate (mTLS) verification.
    #[arg(long, env = "SSYNC_TLS_CLIENT_CA")]
    tls_client_ca: Option<PathBuf>,
    /// Client certificate requirement when `--tls-client-ca` is set (`required` or `optional`).
    #[arg(long, env = "SSYNC_TLS_CLIENT_AUTH", value_enum, default_value_t = TlsClientAuth::Required)]
    tls_client_auth: TlsClientAuth,
}

#[derive(Subcommand, Debug, PartialEq)]
enum Command {
    /// Create a new managed-format data directory from a previously absent
    /// path: it writes the versioned `format` marker and nothing else. It
    /// never converts an existing directory (empty or legacy v1), and it
    /// enables no serving and no sweep: a managed store is served only by
    /// the separate opt-in `--enable-managed` startup (protocol §11),
    /// never by this subcommand.
    InitManaged {
        #[arg(long, env = "SSYNC_DATA_DIR")]
        data_dir: PathBuf,
    },
    /// Finalize an offline-verified restore stage as the service account.
    FinishRestore {
        #[arg(long)]
        data_dir: PathBuf,
    },
    /// Compare the contents and namespace of a locked source and its copy.
    CompareCopy { source: PathBuf, copy: PathBuf },
    /// Preserve a damaged journal and keep its valid prefix, without serving.
    Recover {
        #[arg(long, env = "SSYNC_DATA_DIR")]
        data_dir: PathBuf,
    },
    /// Check an offline data directory without changing it.
    Verify {
        /// Confirm no server uses this source when its LOCK file is missing.
        #[arg(long)]
        source_stopped: bool,
        #[arg(long, env = "SSYNC_DATA_DIR")]
        data_dir: PathBuf,
    },
    /// Verify an offline data directory and stamp its canonical journal prefix
    /// marker (`gc/sweep_v2`) so `--enable-gc-sweep` can reclaim unreferenced blobs.
    UpgradeGc {
        #[arg(long, env = "SSYNC_DATA_DIR")]
        data_dir: PathBuf,
    },
}

fn auth_startup_policy(
    named: Option<&std::path::Path>,
    legacy_file: Option<&std::path::Path>,
    legacy_env: Option<&str>,
) -> anyhow::Result<Policy> {
    // Named mode is exclusive with every legacy credential input; a bad named
    // file never falls back to legacy mode. Fail before storage setup.
    if named.is_some() && (legacy_file.is_some() || legacy_env.is_some_and(|s| !s.is_empty())) {
        bail!("named tokens file is exclusive with --tokens-file/SSYNC_TOKENS_FILE/SSYNC_TOKENS");
    }
    match named {
        Some(path) => Ok(Policy::Named(NamedPolicy::load(path)?)),
        None => Tokens::load(legacy_file, legacy_env).map(Policy::Legacy),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    let opts = Options::parse();
    // MUST (audit 3, storage): a managed store is a separate new-from-empty
    // format, never a flag on an existing v1 directory. This server has no
    // managed serving and no sweep capability: these flags stay rejected, and
    // a managed directory exists only as the explicit `init-managed` marker
    // slice (created from a previously absent path, never converted).
    if opts.managed_store {
        bail!(
            "--enable-gc-sweep/--managed-store are rejected: a v1 directory is \
             permanently excluded from sweep; no managed format exists on this server"
        );
    }
    if opts.enable_gc_sweep && !opts.enable_gc {
        bail!(
            "--enable-gc-sweep/--managed-store are rejected: a v1 directory is \
             permanently excluded from sweep (--enable-gc-sweep requires --enable-gc)"
        );
    }
    // The opt-in managed serving mode serves only a managed store and only
    // the managed routes. The v1 storage extensions do not exist there:
    // refuse the combination instead of silently ignoring flags.
    if opts.enable_managed
        && (opts.enable_checkpoint
            || opts.enable_gc
            || opts.enable_scrub
            || opts.checkpoint_publishers_file.is_some()
            || opts.gc_operators_file.is_some())
    {
        bail!(
            "--enable-managed serves a managed store only: the v1 storage \
             extensions (checkpoint, GC, scrub) do not exist on that surface"
        );
    }
    if let Some(Command::InitManaged { data_dir }) = opts.command {
        let version = ssync_server::managed::init(&data_dir)?;
        println!(
            "managed format {version} initialized in {}",
            data_dir.display()
        );
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(Command::CompareCopy { source, copy }) = opts.command {
        ssync_server::compare_copy(&source, &copy)?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(Command::FinishRestore { data_dir }) = opts.command {
        ssync_server::finish_restore(&data_dir)?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(Command::Recover { data_dir }) = opts.command {
        ssync_server::recover(&data_dir)?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(Command::UpgradeGc { data_dir }) = opts.command {
        ssync_server::upgrade_gc(&data_dir)?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(Command::Verify {
        data_dir,
        source_stopped,
    }) = opts.command
    {
        return Ok(
            if ssync_server::verify_with_options(&data_dir, source_stopped) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            },
        );
    }
    let supplied = match env::var("SSYNC_TOKENS") {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(_) => bail!("invalid SSYNC_TOKENS encoding"),
    };
    let tls_acceptor = match (&opts.tls_cert, &opts.tls_key) {
        (Some(cert), Some(key)) => {
            let tls_cfg = TlsConfig {
                cert_file: cert.clone(),
                key_file: key.clone(),
                client_ca_file: opts.tls_client_ca.clone(),
                client_auth: opts.tls_client_auth,
            };
            Some(tls_cfg.build_acceptor()?)
        }
        (None, None) => {
            if opts.tls_client_ca.is_some() {
                bail!("--tls-client-ca requires --tls-cert and --tls-key");
            }
            None
        }
        _ => bail!("--tls-cert and --tls-key must be specified together"),
    };
    let policy = auth_startup_policy(
        opts.named_tokens_file.as_deref(),
        opts.tokens_file.as_deref(),
        supplied.as_deref(),
    )?;
    let mut term = signal(SignalKind::terminate()).context("cannot subscribe to SIGTERM")?;
    let mut int = signal(SignalKind::interrupt()).context("cannot subscribe to SIGINT")?;
    let mut hup = signal(SignalKind::hangup()).context("cannot subscribe to SIGHUP")?;
    // Fail before storage setup if the supervisor has already gone away.
    // This cannot guarantee the later readiness write: still check and flush it.
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let stdout = io::stdout();
    use rustix::fs::{FileType, fstat};
    // macOS poll reports NVAL for writable devices, including /dev/null.
    if matches!(
        FileType::from_raw_mode(fstat(&stdout)?.st_mode),
        FileType::Fifo | FileType::Socket
    ) {
        let mut fds = [PollFd::new(&stdout, PollFlags::OUT)];
        poll(&mut fds, Some(&Timespec::default()))?;
        if fds[0].revents().intersects(PollFlags::ERR | PollFlags::HUP) {
            bail!("cannot announce listening address: stdout is closed");
        }
    }
    let config = StorageConfig {
        enable_checkpoint: opts.enable_checkpoint,
        checkpoint_publishers: opts
            .checkpoint_publishers_file
            .as_deref()
            .map(|p| Tokens::load(Some(p), None))
            .transpose()?,
        enable_gc: opts.enable_gc,
        enable_gc_sweep: opts.enable_gc_sweep,
        managed_store: opts.managed_store,
        gc_operators: opts
            .gc_operators_file
            .as_deref()
            .map(|p| Tokens::load(Some(p), None))
            .transpose()?,
    };
    let data_dir = opts.data_dir.context("--data-dir required")?;
    let control_path = data_dir.join("control.sock");
    let ops_config = OpsConfig {
        ops_config_file: opts.ops_config_file.clone(),
        enable_limits: opts.enable_limits,
        audit_json: opts.audit_json,
        ops_stats: opts.ops_stats,
        enable_scrub: opts.enable_scrub,
    };
    let server = if opts.enable_managed {
        Server::bind_managed_with_ops(data_dir, opts.listen, policy, ops_config, |addr| {
            let mut out = io::stdout().lock();
            writeln!(out, "listening on {addr}")?;
            out.flush()
        })
        .await?
    } else {
        Server::bind_with_ops(data_dir, opts.listen, policy, config, ops_config, |addr| {
            let mut out = io::stdout().lock();
            writeln!(out, "listening on {addr}")?;
            out.flush()
        })
        .await?
    };
    let server = match tls_acceptor {
        Some(acceptor) => server.with_tls_acceptor(acceptor),
        None => server,
    };
    let server = match opts.gc_grace_seconds {
        Some(secs) => server.with_gc_grace(std::time::Duration::from_secs(secs)),
        None => server,
    };
    // SIGHUP hot-reloads the named credential registry: staged files must be
    // published by rename before the signal. A refused reload leaves the last
    // valid policy live and reports a sanitized outcome.
    let named = server.named_policy();
    let auditor = server.reload_auditor();
    // The control socket shares the data filesystem's namespace: without a
    // free inode it cannot exist. That shortfall degrades to serving without
    // the control surface (the socket is disabled by absence) instead of
    // defeating the documented read-only startup; every other bind failure
    // stays fatal.
    let control_task = match ssync_server::control::ControlSocket::bind(&control_path)
        .context("cannot bind control socket")?
    {
        ssync_server::control::ControlBind::Bound(sock) => Some(tokio::spawn(sock.run(
            named.clone(),
            auditor.clone(),
            server.scrub_control(),
        ))),
        ssync_server::control::ControlBind::Unavailable(_) => None,
    };
    server
        .serve(async move {
            loop {
                tokio::select! {
                    _ = term.recv() => break,
                    _ = int.recv() => break,
                    _ = hup.recv() => {
                        let Some(policy) = named.as_ref() else {
                            auditor.refused();
                            continue;
                        };
                        match policy.reload() {
                            Ok(outcome) => auditor.applied(&outcome),
                            Err(_) => auditor.refused(),
                        }
                    }
                }
            }
        })
        .await?;
    if let Some(control_task) = control_task {
        control_task.abort();
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn default_listener_is_private_even_without_docker() {
        let cmd = Options::command();
        let listen = cmd
            .get_arguments()
            .find(|arg| arg.get_id() == "listen")
            .unwrap();
        assert_eq!(
            listen.get_default_values(),
            &[std::ffi::OsString::from("127.0.0.1:8787")]
        );
    }

    #[test]
    fn init_managed_takes_an_explicit_data_dir() {
        let opts =
            Options::try_parse_from(["ssync-server", "init-managed", "--data-dir", "/tmp/m"])
                .unwrap();
        assert_eq!(
            opts.command,
            Some(Command::InitManaged {
                data_dir: PathBuf::from("/tmp/m")
            })
        );
        // The subcommand is discoverable in the long help.
        let help = Options::command().render_long_help().to_string();
        assert!(help.contains("init-managed"));
    }
}
