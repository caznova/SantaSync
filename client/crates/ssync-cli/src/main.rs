#![forbid(unsafe_code)]
mod browse;
mod cli;
mod import;
mod maintenance;
mod mount;
mod restore;
mod state;
mod ui;
mod verify;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use cli::{Cli, Command, DevicesAction, Endpoint, JoinEndpoint};
use ssync_core::{ROOT_ID, VaultState};
use ssync_net::{Remote, TransportInterrupt};
use ssync_writer::{ImportOptions, ImportRetries, Writer, WriterTransport};
use state::State;
use std::{
    io::{self, Write},
    process::ExitCode,
};
use ui::Ui;

#[cfg(target_os = "macos")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn setup_join(
    s: &State,
    endpoint: JoinEndpoint,
    pair: Option<String>,
    trust_checkpoint: bool,
    strict_h2c: bool,
    ui: &mut Ui,
) -> Result<()> {
    ensure!(
        s.vault.state() == VaultState::NotConfigured,
        "store.db already exists; use a fresh --state"
    );
    let (resolved, token) = if let Some(uri) = pair {
        let claimed = s
            .vault
            .claim_device_pairing(uri, endpoint.device_name.clone())?;
        let token_path = state::write_token(&s.dir, &claimed.token)?;
        (
            Endpoint {
                server: claimed.server_url,
                token_file: token_path,
                device_name: endpoint.device_name,
            },
            zeroize::Zeroizing::new(claimed.token),
        )
    } else {
        let token_file = endpoint
            .token_file
            .context("--token-file is required (or join with --pair)")?;
        let server = endpoint
            .server
            .context("--server is required (or join with --pair)")?;
        let token = state::token(&token_file)?;
        (
            Endpoint {
                server,
                token_file,
                device_name: endpoint.device_name,
            },
            token,
        )
    };
    ui.remember(&token);
    let remote = ImportRetries::new(import::import_http(
        resolved.resolved_server(),
        &token,
        strict_h2c,
    )?);
    let pw = ui.password("SSYNC_PASSWORD", "Vault password: ", false)?;
    setup_with_remote(s, resolved, token, pw, false, trust_checkpoint, remote)
}

fn setup(
    s: &State,
    endpoint: Endpoint,
    create: bool,
    trust_checkpoint: bool,
    strict_h2c: bool,
    ui: &mut Ui,
) -> Result<()> {
    ensure!(
        s.vault.state() == VaultState::NotConfigured,
        "store.db already exists; use a fresh --state"
    );
    let token = state::token(&endpoint.token_file)?;
    ui.remember(&token);
    let remote = ImportRetries::new(import::import_http(
        endpoint.resolved_server(),
        &token,
        strict_h2c,
    )?);
    let pw = ui.password(
        "SSYNC_PASSWORD",
        if create {
            "Choose vault password: "
        } else {
            "Vault password: "
        },
        create,
    )?;
    setup_with_remote(s, endpoint, token, pw, create, trust_checkpoint, remote)
}

fn setup_with_remote<R: WriterTransport>(
    s: &State,
    endpoint: Endpoint,
    token: zeroize::Zeroizing<String>,
    mut pw: zeroize::Zeroizing<String>,
    create: bool,
    trust_checkpoint: bool,
    remote: R,
) -> Result<()> {
    let recovery = if create {
        let (id, key) = match Writer::create(&remote, &pw) {
            Ok((writer, key)) => (writer.vault_id(), key),
            Err(ssync_writer::Error::UnconfirmedCreate {
                vault,
                served,
                key,
                cause,
            }) => {
                writeln!(
                    io::stdout().lock(),
                    "Unconfirmed creation: this recovery key belongs to vault {} and to no other.\n{}",
                    hex::encode(vault),
                    key.to_text().as_str()
                )?;
                io::stdout().flush()?;
                if let Some(other) = served {
                    anyhow::bail!(
                        "the server now serves another vault ({}); the printed key is not for it",
                        hex::encode(other)
                    );
                }
                anyhow::bail!("vault creation unconfirmed: {cause}");
            }
            Err(e) => return Err(e.into()),
        };
        // Once creation is acknowledged there is no second chance to show this key,
        // even if configuring local SQLite fails. Never save or log the plaintext RK.
        writeln!(
            io::stdout().lock(),
            "Store this recovery key for vault {} somewhere safe; it is shown only once:\n{}",
            hex::encode(id),
            key.to_text().as_str()
        )?;
        io::stdout().flush()?;
        Some((id, key))
    } else {
        None
    };
    // Settings stay in memory until this unlock creates the encrypted store and the header.
    s.vault.configure(
        endpoint.resolved_server().to_owned(),
        token.to_string(),
        endpoint.device_name,
    )?;
    if let Some((id, key)) = recovery {
        if let Err(e) = s.vault.unlock_with_recovery_key(key.to_text().to_string()) {
            if let Ok(Some(wire)) = remote.requests().get_vault()
                && let Ok(h) = ssync_format::VaultHeader::from_json(&wire.bytes)
                && h.vault_id() != &id
            {
                anyhow::bail!(
                    "instead of the vault just created, the server now serves another vault ({}); the printed key is not for it",
                    hex::encode(h.vault_id())
                );
            }
            return Err(e)
                .context("could not authenticate the vault just created with its recovery key");
        }
    } else if s.vault.state() != VaultState::Unlocked {
        s.vault.unlock_with_password(std::mem::take(&mut *pw))?;
    }
    drop(pw);
    if !create {
        s.vault.set_checkpoint_trust(trust_checkpoint);
        sync(s)?;
        println!(
            "joined vault {}",
            hex::encode(s.settings(&s.store()?)?.vault_id)
        );
    }
    Ok(())
}

fn validate_writer(s: &State, cfg: &state::Settings) -> Result<()> {
    Ok(ssync_writer::validate_existing_state(
        &s.dir,
        cfg.vault_id,
        &s.master()?.local_key(),
    )?)
}

fn sync(s: &State) -> Result<()> {
    let r = s.sync_now()?;
    println!(
        "sync head_seq={} applied_records={} rejected_records={} changed={}",
        r.head_seq, r.applied_records, r.rejected_records, r.changed
    );
    ensure!(r.rejected_records == 0, "one or more log records rejected");
    Ok(())
}

fn show<T: ToString>(v: Option<T>) -> String {
    v.map_or_else(|| "-".to_string(), |v| v.to_string())
}

fn status_with_remote(
    s: &State,
    db: &rusqlite::Connection,
    cfg: &state::Settings,
    remote: &dyn Remote,
    stop: &TransportInterrupt,
    ui: &Ui,
) -> Result<()> {
    let head = match remote.log_head() {
        Ok(head) => head,
        Err(_) if stop.is_interrupted() => anyhow::bail!("status interrupted"),
        Err(e) => return Err(e.into()),
    };
    ensure!(!stop.is_interrupted(), "status interrupted");
    let v = &s.vault;
    let f = v.folder_stats(ROOT_ID.into())?;
    let storage = v.storage_stats()?;
    let status = v.vault_status()?;
    let stats = remote.stats().ok();
    let local: u64 = db.query_row("SELECT cursor FROM config", [], |r| r.get(0))?;
    println!(
        "server={}\nhead_seq={}\nindexed_seq={}\nfiles={}\ndirectories={}\ntotal_bytes={}\npinned_bytes={}\ncache_bytes={}\nthumb_bytes={}\nindex_bytes={}",
        ui.field(&cfg.url),
        head,
        local,
        f.file_count,
        f.dir_count,
        f.total_bytes,
        storage.pinned_bytes,
        storage.cache_bytes,
        storage.thumb_bytes,
        storage.index_bytes
    );
    println!(
        "last_sync_at_ms={}\nquota_bytes={}\nused_bytes={}",
        show(status.last_sync_at_ms),
        show(stats.as_ref().and_then(|s| s.quota_bytes)),
        show(stats.as_ref().and_then(|s| s.used_bytes))
    );
    println!("vault_id={}", hex::encode(cfg.vault_id));
    Ok(())
}

fn devices(v: &ssync_core::Vault, action: DevicesAction) -> Result<()> {
    match action {
        DevicesAction::Ls => {
            for d in v.list_devices()? {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    d.device_id,
                    d.role,
                    d.name,
                    show(d.created_at_ms),
                    show(d.last_sync_at_ms)
                );
            }
        }
        DevicesAction::Pair { role, ttl, name } => {
            let qr = v.create_device_pairing(name, role, ttl)?;
            println!(
                "pairing_id={}\npairing_code={}\nexpires_at_ms={}\nuri={}",
                qr.pairing_id, qr.pairing_code, qr.expires_at_ms, qr.uri
            );
            println!("{}", qr.terminal);
        }
        DevicesAction::Revoke { device_id } => {
            v.revoke_device(device_id)?;
            println!("revoked");
        }
    }
    Ok(())
}

fn run(args: Cli, ui: &mut Ui) -> Result<()> {
    let strict_h2c = args.strict_h2c;
    match &args.command {
        Command::Init(e) => import::validate_strict_h2c_origin(e.resolved_server(), strict_h2c)?,
        Command::Join { endpoint, pair, .. } => {
            if let Some(uri) = pair {
                let (url, _) = ssync_core::parse_pairing_uri(uri)?;
                import::validate_strict_h2c_origin(&url, strict_h2c)?;
            } else if let Some(server) = &endpoint.server {
                import::validate_strict_h2c_origin(server, strict_h2c)?;
            }
        }
        _ => (),
    }
    let state = state::state_path(args.state)?;
    let setup_cmd = matches!(args.command, Command::Init(_) | Command::Join { .. });
    let source = match &args.command {
        Command::Import { local_dir, .. } => Some(local_dir.as_path()),
        _ => None,
    };
    let pinned = source.map(ssync_writer::ImportSource::open).transpose()?;
    let mut s = State::open(&state, setup_cmd, pinned.as_ref())?;
    s.vault.set_strict_h2c(strict_h2c);
    let command = match args.command {
        Command::Init(e) => return setup(&s, e, true, false, strict_h2c, ui),
        Command::Join {
            endpoint,
            trust_checkpoint,
            pair,
        } => return setup_join(&s, endpoint, pair, trust_checkpoint, strict_h2c, ui),
        other => other,
    };
    ensure!(
        s.vault.state() != VaultState::NotConfigured,
        "not configured; use init or join first"
    );
    let mut pw = ui.password("SSYNC_PASSWORD", "Vault password: ", false)?;
    // Everything else in the state directory, settings included, needs the vault key. After a
    // password change on another device the old password works until a sync refreshes the header.
    let v = &s.vault;
    // passwd and rotate-recovery-key need another authentication: the If-Match target's password wrap.
    if matches!(command, Command::Passwd | Command::RotateRecoveryKey) {
        v.unlock_with_password(pw.to_string())?;
    } else {
        v.unlock_with_password(std::mem::take(&mut *pw))?;
    }
    let db = s.store()?;
    let mut cfg = s.settings(&db)?;
    cfg.strict_h2c = strict_h2c;
    import::validate_strict_h2c_origin(&cfg.url, strict_h2c)?;
    if pinned.is_none() {
        validate_writer(&s, &cfg)?;
    }
    ui.remember(&cfg.token);
    match command {
        Command::Import {
            local_dir: _,
            to,
            no_thumbs,
            no_compression,
            repair,
            jobs,
            batch_small,
        } => {
            let opts = ImportOptions {
                to,
                thumbnails: !no_thumbs,
                compression: !no_compression,
                repair,
                jobs: jobs.get(),
                device_name: cfg.device.clone(),
                batch_small,
            };
            return import::run(
                &s,
                &cfg,
                pinned.expect("import source pinned"),
                opts,
                strict_h2c,
                ui,
            );
        }
        Command::Passwd => {
            let new = ui.password("SSYNC_NEW_PASSWORD", "New vault password: ", true)?;
            let (remote, stop) = cfg.remote()?;
            let bytes = match ssync_writer::change_unlocked_password(
                &remote,
                pw,
                new,
                s.master()?,
                &cfg.vault_id,
            ) {
                Ok(bytes) => bytes,
                Err(_) if stop.is_interrupted() => anyhow::bail!("password change interrupted"),
                Err(e) => return Err(e.into()),
            };
            s.install_header(&bytes)?;
            println!("password changed");
            return Ok(());
        }
        Command::RotateRecoveryKey => {
            let (remote, stop) = cfg.remote()?;
            let (bytes, key) = match ssync_writer::rotate_unlocked_recovery_key(
                &remote,
                pw,
                s.master()?,
                &cfg.vault_id,
            ) {
                Ok(rotated) => rotated,
                Err(ssync_writer::Error::UnconfirmedRecoveryRotate { vault, key, cause }) => {
                    writeln!(
                        io::stdout().lock(),
                        "Unconfirmed recovery key rotation: this recovery key belongs to vault {} and to no other.\n{}",
                        hex::encode(vault),
                        key.to_text().as_str()
                    )?;
                    io::stdout().flush()?;
                    anyhow::bail!("recovery key rotation unconfirmed: {cause}");
                }
                Err(_) if stop.is_interrupted() => {
                    anyhow::bail!("recovery key rotation interrupted")
                }
                Err(e) => return Err(e.into()),
            };
            // Print and flush before touching local disk so an acknowledged one-time key is never lost.
            writeln!(
                io::stdout().lock(),
                "Store this recovery key for vault {} somewhere safe; it is shown only once:\n{}",
                hex::encode(cfg.vault_id),
                key.to_text().as_str()
            )?;
            io::stdout().flush()?;
            s.install_header(&bytes)?;
            return Ok(());
        }
        _ => (),
    }
    match command {
        Command::Sync { auto_checkpoint } => {
            sync(&s)?;
            if auto_checkpoint && let Some(outcome) = v.auto_checkpoint(10_000)? {
                println!("checkpoint {outcome:?}");
            }
            Ok(())
        }
        Command::Checkpoint => maintenance::checkpoint(&s),
        Command::Compact => maintenance::compact(&s),
        Command::Gc { action } => maintenance::gc(&s, action),
        Command::Mount {
            remote_path,
            mountpoint,
            read_only,
        } => mount::run(&s, &remote_path, &mountpoint, read_only),
        Command::Scrub { status: true } => maintenance::scrub_status(&cfg),
        Command::Scrub { status: false } => verify::verify(&s, &db, &cfg, true, ui),
        Command::SyncFolder(folder) => maintenance::folder(&s, folder, None),
        Command::Watch { folder, interval } => maintenance::folder(&s, folder, Some(interval)),
        Command::Ls { remote_dir, long } => browse::ls(v, &remote_dir, long, ui),
        Command::Find { query } => browse::find(v, &query, ui),
        Command::Get {
            remote_path,
            local_path,
            jobs,
            resume,
        } => restore::get(&s, &remote_path, &local_path, jobs as usize, resume, ui),
        Command::Verify { deep } => verify::verify(&s, &db, &cfg, deep, ui),
        Command::Pin { ref remote_path } | Command::Unpin { ref remote_path } => Ok(v.set_pinned(
            browse::resolve(v, remote_path)?.id,
            matches!(command, Command::Pin { .. }),
        )?),
        Command::Pull => {
            // An exhaustive step skips individual bad files but visits every other pin once.
            // Bounded steps could keep retrying a damaged prefix on every iteration.
            let sync = s.sync_now()?;
            println!("pull rejected_records={}", sync.rejected_records);
            let p = v.pin_download_step(u64::MAX)?;
            let failed = p.failed_files;
            println!(
                "pull downloaded_bytes={} remaining_bytes={} remaining_files={} failed_files={} done={}",
                p.downloaded_bytes, p.remaining_bytes, p.remaining_files, failed, p.done
            );
            ensure!(failed == 0 && p.done, "pinned files could not be fetched");
            ensure!(
                sync.rejected_records == 0,
                "one or more log records rejected"
            );
            Ok(())
        }
        Command::Status => {
            let (remote, stop) = cfg.remote()?;
            status_with_remote(&s, &db, &cfg, &remote, &stop, ui)
        }
        Command::Devices { action } => devices(v, action),
        Command::Trash { action } => browse::trash(v, action, ui),
        Command::Versions { action } => browse::versions(v, action, ui),
        Command::Init(_)
        | Command::Join { .. }
        | Command::Import { .. }
        | Command::Passwd
        | Command::RotateRecoveryKey => {
            unreachable!("handled before reader unlock")
        }
    }
}

fn main() -> ExitCode {
    // Set before any library/worker threads start. Also covers SQLite sidecars,
    // temp files, cache shards and lock files created inside the core/writer crates.
    rustix::process::umask(rustix::fs::Mode::from_bits_truncate(0o077));
    let args = match Cli::try_parse() {
        Ok(args) => args,
        Err(e) if !e.use_stderr() => e.exit(), // requested help or version
        Err(_) => {
            // Clap diagnostics can repeat a mistyped argument (including a credential).
            eprintln!("ssync: invalid arguments; see ssync --help");
            return ExitCode::FAILURE;
        }
    };
    let mut ui = Ui::from_env();
    match run(args, &mut ui) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ssync: {}", ui.field(&format!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod strict_h2c_cli_tests {
    use super::*;
    use std::{os::unix::fs::PermissionsExt, sync::Arc};
    use zeroize::Zeroizing;

    fn private_dir(parent: &std::path::Path, name: &str) -> std::path::PathBuf {
        let p = parent.join(name);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        p
    }

    #[test]
    fn strict_h2c_rejects_https_before_any_state_change() {
        let root = tempfile::tempdir().unwrap();
        let token_file = root.path().join("token");
        std::fs::write(&token_file, "x".repeat(32)).unwrap();
        let missing_state = root.path().join("never-created-state");

        for cmd in [
            Command::Init(Endpoint {
                server: "https://example.invalid".into(),
                token_file: token_file.clone(),
                device_name: "dev1".into(),
            }),
            Command::Join {
                endpoint: JoinEndpoint {
                    server: Some("https://example.invalid".into()),
                    token_file: Some(token_file.clone()),
                    device_name: "dev2".into(),
                },
                trust_checkpoint: false,
                pair: None,
            },
        ] {
            let cli = Cli {
                state: Some(missing_state.clone()),
                strict_h2c: true,
                command: cmd,
            };
            let mut ui = Ui::default();
            assert!(run(cli, &mut ui).is_err());
            assert!(
                !missing_state.exists(),
                "init/join with --strict-h2c on https:// must fail before creating state"
            );
        }

        // Configured origin validation also rejects https:// before any network call.
        assert!(import::validate_strict_h2c_origin("https://example.invalid/v1", true).is_err());
        assert!(import::validate_strict_h2c_origin("https://example.invalid/v1", false).is_ok());
        assert!(import::validate_strict_h2c_origin("http://127.0.0.1:9/v1", true).is_ok());
    }

    #[test]
    fn cli_init_join_sync_status_deep_verify_and_get_over_memory_remote() {
        let root = tempfile::tempdir().unwrap();
        let mem = ssync_net::MemoryRemote::new();
        let token_file = root.path().join("token");
        let token = Zeroizing::new("x".repeat(32));
        std::fs::write(&token_file, token.as_str()).unwrap();
        let pw = Zeroizing::new("test-vault-password".to_owned());

        // 1. init
        let init_dir = private_dir(root.path(), "state-init");
        let init_path = state::utf8(&init_dir).unwrap();
        let mut init_vault = ssync_core::Vault::open_with_remote(
            init_path.clone(),
            init_path,
            Box::new(mem.clone()),
        )
        .unwrap();
        init_vault.set_strict_h2c(true);
        let s_init = State {
            dir: init_dir,
            vault: init_vault,
        };
        let ui = Ui::default();
        setup_with_remote(
            &s_init,
            Endpoint {
                server: "http://127.0.0.1:9".into(),
                token_file: token_file.clone(),
                device_name: "importer".into(),
            },
            token.clone(),
            pw.clone(),
            true,
            false,
            ImportRetries::new(mem.clone()),
        )
        .unwrap();

        for create in [true, false] {
            let endpoint = Endpoint {
                server: "http://127.0.0.1:9".into(),
                token_file: root.path().join("missing"),
                device_name: "dev".into(),
            };
            let err =
                setup(&s_init, endpoint, create, false, true, &mut Ui::default()).unwrap_err();
            assert_eq!(
                err.to_string(),
                "store.db already exists; use a fresh --state"
            );
        }

        // Import one file into the in-memory vault so sync/status/verify/get have real data.
        let src_dir = root.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("hello.txt"), b"hello strict h2c").unwrap();
        let db_init = s_init.store().unwrap();
        let cfg_init = s_init.settings(&db_init).unwrap();
        let pinned = ssync_writer::ImportSource::open(&src_dir).unwrap();
        let opts = ImportOptions {
            to: "/".into(),
            thumbnails: false,
            compression: false,
            repair: false,
            jobs: 1,
            device_name: cfg_init.device.clone(),
            batch_small: false,
        };
        pinned
            .import_with_session(
                &ImportRetries::new(mem.clone()),
                &s_init.master().unwrap(),
                cfg_init.vault_id,
                &s_init.dir,
                &opts,
                |_| {},
            )
            .unwrap();

        // 2. join (also runs initial sync)
        let join_dir = private_dir(root.path(), "state-join");
        let join_path = state::utf8(&join_dir).unwrap();
        let mut join_vault = ssync_core::Vault::open_with_remote(
            join_path.clone(),
            join_path,
            Box::new(mem.clone()),
        )
        .unwrap();
        join_vault.set_strict_h2c(true);
        let s_join = State {
            dir: join_dir,
            vault: join_vault,
        };
        setup_with_remote(
            &s_join,
            Endpoint {
                server: "http://127.0.0.1:9".into(),
                token_file,
                device_name: "restorer".into(),
            },
            token,
            pw,
            false,
            false,
            ImportRetries::new(mem.clone()),
        )
        .unwrap();

        // 3. sync
        sync(&s_join).unwrap();

        // 4. status
        let db_join = s_join.store().unwrap();
        let mut cfg_join = s_join.settings(&db_join).unwrap();
        cfg_join.strict_h2c = true;
        let stop = Arc::new(TransportInterrupt::new());
        status_with_remote(&s_join, &db_join, &cfg_join, &mem, &stop, &ui).unwrap();

        // 5. verify --deep
        verify::verify_with_remote(&s_join, &db_join, &cfg_join, true, || Ok((mem, stop)), &ui)
            .unwrap();

        // 6. get
        let dest = root.path().join("out.txt");
        restore::get(&s_join, "/hello.txt", &dest, 1, false, &ui).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello strict h2c");

        s_join.vault.lock().unwrap();
        verify::verify_with_remote::<ssync_net::MemoryRemote>(
            &s_join,
            &db_join,
            &cfg_join,
            true,
            || panic!("remote requested before successful sync"),
            &ui,
        )
        .unwrap_err();
    }
}
