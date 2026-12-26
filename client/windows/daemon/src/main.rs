//! ssync-win-daemon: NDJSON over stdio, one request per line, replies matched by `id`.
#[path = "../../../macos/daemon/src/error.rs"]
mod error;
#[allow(dead_code)]
#[path = "../../../macos/daemon/src/events.rs"]
mod events;
mod overlay;
mod rpc;
#[allow(dead_code)]
#[path = "../../../macos/daemon/src/state.rs"]
mod state;
#[path = "../../../macos/daemon/src/upload_cooldown.rs"]
mod upload_cooldown;
mod vfs;
#[cfg(windows)]
mod cfapi;
#[allow(dead_code)]
mod cfapi_abi;
#[cfg(windows)]
mod winfsp;
mod winfsp_abi;
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::{self, BufRead, Read, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};
use zeroize::{Zeroize, Zeroizing};

fn wipe(v: &mut Value) {
    match v {
        Value::String(s) => s.zeroize(),
        Value::Object(m) => m.values_mut().for_each(wipe),
        Value::Array(a) => a.iter_mut().for_each(wipe),
        _ => (),
    }
}
fn send(mut out: Value) {
    let mut line = Zeroizing::new(serde_json::to_vec(&out).unwrap_or_default());
    wipe(&mut out);
    line.push(b'\n');
    let mut w = io::stdout().lock();
    let _ = w.write_all(&line).and_then(|()| w.flush());
}
fn reply(id: u64, r: anyhow::Result<Value>) {
    send(match r {
        Ok(v) => json!({"id":id,"ok":true,"result":v}),
        Err(e) => json!({"id":id,"ok":false,"error":error::safe(&e)}),
    })
}

struct Request {
    id: u64,
    method: String,
    params: Value,
    epoch: u64,
}

impl Drop for Request {
    fn drop(&mut self) {
        wipe(&mut self.params);
    }
}

/// The lane thread drains Core's driver separately from lifecycle and live policy RPCs.
/// A row operation signals the driver first, settles after it yields, and then the lane
/// resumes any parked run. No cancellation of an already-sent blob write is implied.
fn drive(
    worker: &rpc::Daemon,
    lane: &rpc::durable::DurableLane,
    mut p: rpc::durable::Parked,
) -> Result<()> {
    let token = lane.begin();
    let result = rpc::durable::run(worker, lane, p.max, &token);
    let result = lane.local(|| result);
    let interrupted = lane.end(&token);
    if lane.is_retired() {
        return Ok(());
    }
    match result {
        Ok((jobs, _core_done)) => {
            let newly_done = add_newly_done(&mut p.seen_done, &jobs);
            if newly_done > 0 {
                let _ = worker.catalog_changed();
            }
            let result = Ok(json!({"done":p.done.saturating_add(newly_done),"jobs":jobs.clone()}));
            lane.finish(p.reply_id, || {
                events::event("durable_transfers_changed", json!({"jobs":jobs}));
                Ok(reply(p.reply_id, result))
            })
        }
        Err(_) if interrupted => {
            match lane.local(|| rpc::durable::jobs(worker)) {
                Ok(jobs) => {
                    let newly_done = add_newly_done(&mut p.seen_done, &jobs);
                    if newly_done > 0 {
                        let _ = worker.catalog_changed();
                    }
                    p.done = p.done.saturating_add(newly_done);
                    lane.park(p.reply_id, p.max, p.seen_done, p.done);
                    Ok(())
                }
                Err(e) => {
                    // Retirement can win after end() reported an interruption.
                    // Settle this run, but keep draining queued control replies.
                    lane.finish(p.reply_id, || Ok(reply(p.reply_id, Err(e))))
                }
            }
        }
        Err(e) => {
            let result = Err(e);
            lane.finish(p.reply_id, || {
                worker.observe(&result);
                rpc::durable::changed(worker);
                Ok(reply(p.reply_id, result))
            })
        }
    }
}
fn done_ids(jobs: &[Value]) -> HashSet<u64> {
    jobs.iter()
        .filter(|j| j["state"] == "done")
        .filter_map(|j| j["id"].as_u64())
        .collect()
}
fn add_newly_done(seen: &mut HashSet<u64>, jobs: &[Value]) -> u32 {
    let newly_done: Vec<_> = done_ids(jobs).difference(seen).copied().collect();
    let count = newly_done.len() as u32;
    seen.extend(newly_done);
    count
}
type DurableMsg = (Request, Option<mpsc::Sender<()>>);

fn durable_lane(
    worker: Arc<rpc::Daemon>,
    lane: rpc::durable::DurableLane,
    lines: std::sync::mpsc::Receiver<DurableMsg>,
) -> Result<()> {
    for (r, barrier) in lines {
        if lane.is_retired() {
            // Reserved runs belong to retire()/finish(); queued controls do not.
            if r.method != "transfer_run_queue" {
                reply(r.id, Err(ssync_core::SsyncError::Cancelled.into()));
            }
            drop(barrier);
            continue;
        }
        if r.method == "transfer_run_queue" {
            drop(barrier);
            let start = lane.local(|| {
                Ok((
                    rpc::durable::parse_max(&r.params)?,
                    done_ids(&rpc::durable::jobs(&worker)?),
                ))
            });
            match start {
                Ok((max, seen_done)) => drive(
                    &worker,
                    &lane,
                    rpc::durable::Parked {
                        reply_id: r.id,
                        max,
                        seen_done,
                        done: 0,
                    },
                )?,
                Err(e) => {
                    lane.finish(r.id, || Ok(reply(r.id, Err(e))))?;
                }
            }
        } else {
            let result = lane.local(|| rpc::durable::call(&worker, &r.method, &r.params));
            reply(r.id, result);
            lane.settled();
            drop(barrier);
            if let Some(p) = lane.take_parked() {
                drive(&worker, &lane, p)?;
            }
        }
    }
    Ok(())
}

fn forward_durable(
    worker: &Arc<rpc::Daemon>,
    sender: &mut Option<(rpc::durable::DurableLane, std::sync::mpsc::Sender<DurableMsg>)>,
    r: Request,
    barrier: Option<mpsc::Sender<()>>,
    epoch: &AtomicU64,
) -> Result<()> {
    let valid = if !r.params.is_object() {
        Err(error::invalid())
    } else {
        match r.method.as_str() {
            "transfer_run_queue" => rpc::durable::parse_max(&r.params).map(drop),
            "transfer_cancel" | "transfer_resume" | "transfer_remove" => {
                rpc::durable::job_id(&r.params).map(drop)
            }
            _ => Ok(()),
        }
    };
    if let Err(e) = valid {
        reply(r.id, Err(e));
        return Ok(());
    }
    let lane = {
        let lane = worker.durable.lock().unwrap();
        if r.epoch != epoch.load(Ordering::Acquire) {
            return Err(ssync_core::SsyncError::Cancelled.into());
        }
        lane.clone()
    };
    if !sender.as_ref().is_some_and(|(old, _)| lane.same(old)) {
        let (tx, rx) = std::sync::mpsc::channel();
        let (worker, session_lane) = (worker.clone(), lane.clone());
        // A retired worker may still be waiting for a blob response. A new session
        // has its own lane, and never waits for any of those obsolete requests.
        std::thread::spawn(move || durable_lane(worker, session_lane, rx));
        *sender = Some((lane.clone(), tx));
    }
    let admitted = if r.method == "transfer_run_queue" {
        lane.reserve(r.id)
    } else {
        lane.interrupt_for_control()
    };
    if let Err(e) = admitted {
        reply(r.id, Err(e));
        return Ok(());
    }
    let id = r.id;
    let is_run = r.method == "transfer_run_queue";
    if sender.as_ref().unwrap().1.send((r, barrier)).is_err() {
        *sender = None;
        if let Some(run_id) = lane.retire() {
            reply(run_id, Err(ssync_core::SsyncError::Cancelled.into()));
        }
        if !is_run {
            reply(id, Err(ssync_core::SsyncError::Cancelled.into()));
        }
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    ssync_win_platform::harden_process()?;
    let mut state_dir: Option<PathBuf> = None;
    let mut match_mode: Option<bool> = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--state-dir" {
            let dir = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("usage: ssync-win-daemon [--state-dir DIR]"))?;
            anyhow::ensure!(state_dir.replace(PathBuf::from(dir)).is_none());
        } else if arg == "--match-password" || arg == "--match-recovery" {
            let is_recovery = arg == "--match-recovery";
            anyhow::ensure!(match_mode.replace(is_recovery).is_none());
        } else {
            anyhow::bail!("usage: ssync-win-daemon [--state-dir DIR]");
        }
    }
    if let Some(recovery) = match_mode {
        let mut input = Zeroizing::new(String::new());
        io::stdin().take(65537).read_to_string(&mut input)?;
        anyhow::ensure!(!input.is_empty() && input.len() <= 65536);
        let root = match state_dir {
            Some(dir) => dir,
            None => ssync_win_platform::default_state_dir().ok_or_else(error::invalid)?,
        };
        let result = match_profile(&root, &input, recovery)?;
        println!("{result}");
        return Ok(());
    }
    let dir = match state_dir {
        Some(d) => d,
        None => ssync_win_platform::default_state_dir().ok_or_else(error::invalid)?,
    };
    let daemon = Arc::new(rpc::Daemon::open(&dir)?);
    let epoch = Arc::new(AtomicU64::new(0));
    let (tx, rx) = mpsc::sync_channel::<(Request, Option<rpc::Job>, Option<mpsc::Sender<()>>)>(512);
    let d = &daemon;
    let worker_daemon = daemon.clone();
    let generation = epoch.clone();
    let worker = std::thread::spawn(move || {
        let d = &worker_daemon;
        let mut durable = None;
        for (mut r, job, barrier) in rx {
            if r.epoch != generation.load(Ordering::Acquire) {
                reply(r.id, Err(ssync_core::SsyncError::Cancelled.into()));
                continue;
            }
            if matches!(
                r.method.as_str(),
                "transfer_enqueue"
                    | "transfer_run_queue"
                    | "transfer_cancel"
                    | "transfer_resume"
                    | "transfer_remove"
            ) {
                let id = r.id;
                if let Err(e) = forward_durable(d, &mut durable, r, barrier, &generation) {
                    reply(id, Err(e));
                }
            } else {
                let recovery_reply =
                    matches!(r.method.as_str(), "init_vault" | "rotate_recovery_key");
                let result = match job {
                    Some(job) => d.transfer(&r.method, &r.params, &job),
                    None => d.call(&r.method, &mut r.params),
                };
                if r.epoch == generation.load(Ordering::Acquire) {
                    d.observe(&result);
                    reply(r.id, result);
                } else if recovery_reply && result.is_ok() {
                    reply(r.id, result);
                } else {
                    if let Ok(mut retired) = result {
                        wipe(&mut retired);
                    }
                    reply(r.id, Err(ssync_core::SsyncError::Cancelled.into()));
                }
                drop(barrier);
            }
        }
    });
    let mut stdin = io::stdin().lock();
    let mut barrier: Option<mpsc::Receiver<()>> = None;
    let input = (|| -> anyhow::Result<()> {
        loop {
            let mut line = Zeroizing::new(Vec::new());
            if stdin.by_ref().take(1 << 20).read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if line.last() != Some(&b'\n') {
                reply(0, Err(error::invalid()));
                break;
            }
            let Ok(mut req) = serde_json::from_slice::<Value>(&line) else {
                reply(0, Err(error::invalid()));
                continue;
            };
            let id = req.get("id").and_then(Value::as_u64);
            let method = req.get("method").and_then(Value::as_str).map(str::to_owned);
            let (Some(id), Some(method)) = (id, method) else {
                wipe(&mut req);
                reply(id.unwrap_or(0), Err(error::invalid()));
                continue;
            };
            let mut p = req.get_mut("params").map(Value::take).unwrap_or(json!({}));
            wipe(&mut req);
            if !p.is_object() {
                wipe(&mut p);
                reply(id, Err(error::invalid()));
                continue;
            }
            let mut r = Request {
                id,
                method,
                params: p,
                epoch: epoch.load(Ordering::Relaxed),
            };
            match r.method.as_str() {
                "cancel_upload" | "cancel_export" | "set_transfer_limits" => {
                    reply(id, d.call(&r.method, &mut r.params));
                    continue;
                }
                "lock" | "shutdown" => {
                    d.begin_lock();
                    epoch.fetch_add(1, Ordering::AcqRel);
                    if let Some(done) = barrier.take() {
                        let _ = done.recv();
                    }
                    let result = d.lock().map(|_| {
                        if r.method == "lock" {
                            json!({"locked":true})
                        } else {
                            json!({"ok":true})
                        }
                    });
                    reply(id, result);
                    if r.method == "shutdown" {
                        return Ok(());
                    }
                    continue;
                }
                _ => (),
            }
            let job = match d.register_transfer(&r.method, &r.params) {
                Ok(job) => job,
                Err(e) => {
                    reply(id, Err(e));
                    continue;
                }
            };
            let interruptible = matches!(
                r.method.as_str(),
                "status"
                    | "storage_stats"
                    | "probe_server"
                    | "list_children"
                    | "get_node"
                    | "ancestors"
                    | "search"
                    | "thumbnail"
                    | "read_file_preview"
                    | "read_file_range"
                    | "version_history_limit"
                    | "list_trash"
                    | "list_node_versions"
                    | "list_deleted_nodes"
                    | "read_node_version_preview"
                    | "export_node_version"
                    | "server_stats"
                    | "create_device_pairing"
                    | "join_with_pairing_uri"
                    | "list_devices"
                    | "revoke_device"
                    | "list_sync_folders"
                    | "run_sync_folder"
                    | "gc_declare_retry"
                    | "managed_sweep_preview"
                    | "managed_sweep_cancel"
                    | "managed_sweep_confirm"
                    | "export_file"
                    | "list_pins"
                    | "pin_download_step"
                    | "update_connection"
                    | "transfer_policy_block"
                    | "set_network_class"
                    | "transfer_list"
                    | "transfer_run_queue"
                    | "active_folder"
                    | "set_active_folder"
            );
            let (ack, wait) = (!interruptible).then(mpsc::channel).unzip();
            match tx.try_send((r, job, ack)) {
                Ok(()) => {
                    if wait.is_some() {
                        barrier = wait;
                    }
                }
                Err(mpsc::TrySendError::Full(_)) => {
                    reply(id, Err(ssync_core::SsyncError::Cancelled.into()))
                }
                Err(mpsc::TrySendError::Disconnected(_)) => anyhow::bail!("RPC worker stopped"),
            }
        }
        Ok(())
    })();
    d.begin_lock();
    epoch.fetch_add(1, Ordering::AcqRel);
    if let Some(done) = barrier.take() {
        let _ = done.recv();
    }
    let locked = d.lock();
    drop(tx);
    // ponytail: join completed workers only; local cleanup is finished even if an old source read has not returned.
    if worker.is_finished() {
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("RPC worker stopped"))?;
    }
    input.and(locked)
}

fn match_profile(default: &std::path::Path, secret: &str, recovery: bool) -> Result<String> {
    use ssync_format::{Error, RecoveryKey, VaultHeader};
    let root = default
        .parent()
        .ok_or_else(error::invalid)?
        .join("SsyncApp");
    let mut profiles = vec![("0".repeat(32), default.to_path_buf())];
    if root.try_exists()? {
        anyhow::ensure!(!std::fs::symlink_metadata(&root)?.is_symlink());
        #[cfg(windows)]
        anyhow::ensure!(!ssync_win32::stat(&root)?.is_reparse);
        for entry in std::fs::read_dir(root)? {
            let entry = entry?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || id == profiles[0].0 {
                continue;
            }
            let ft = entry.file_type()?;
            anyhow::ensure!(!ft.is_symlink());
            if !ft.is_dir() {
                continue;
            }
            #[cfg(windows)]
            anyhow::ensure!(!ssync_win32::stat(&entry.path())?.is_reparse);
            profiles.push((id, entry.path().join("state")));
        }
    }
    let mut selected = None;
    let mut ambiguous = false;
    for (id, dir) in profiles {
        if !dir.try_exists()? {
            continue;
        }
        anyhow::ensure!(!std::fs::symlink_metadata(&dir)?.is_symlink());
        #[cfg(windows)]
        anyhow::ensure!(!ssync_win32::stat(&dir)?.is_reparse);
        let path = dir.join("header");
        if !path.try_exists()? || !dir.join("store.db").try_exists()? {
            continue;
        }
        anyhow::ensure!(std::fs::symlink_metadata(&path)?.is_file());
        #[cfg(windows)]
        let file = ssync_win32::open_file_nofollow_ro(&path)?;
        #[cfg(not(windows))]
        let file = std::fs::File::open(&path)?;
        let mut buf = Vec::new();
        file.take(4097).read_to_end(&mut buf)?;
        anyhow::ensure!(buf.len() <= 4096);
        let header = VaultHeader::from_json(&buf)?;
        let opened = if recovery {
            match RecoveryKey::parse(secret) {
                Ok(key) => header.open_with_recovery_key(&key),
                Err(Error::InvalidRecoveryText) => Err(Error::WrongRecoveryKey),
                Err(e) => Err(e),
            }
        } else {
            header.open_with_password(secret)
        };
        match opened {
            Ok(_) => ambiguous |= selected.replace(id).is_some(),
            Err(Error::WrongPassword | Error::WrongRecoveryKey) => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(if ambiguous {
        "ambiguous".into()
    } else {
        selected.unwrap_or_else(|| "none".into())
    })
}

#[test]
fn local_routing_requires_one_authenticated_header() {
    use ssync_format::VaultHeader;
    let tmp = tempfile::tempdir().unwrap();
    let first = tmp.path().join("sSync");
    let id = "a".repeat(32);
    let second = tmp.path().join("SsyncApp").join(&id).join("state");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let (a, _, _) = VaultHeader::create("first-password").unwrap();
    let (b, _, recovery) = VaultHeader::create("second-password").unwrap();
    std::fs::write(first.join("header"), a.to_json().unwrap()).unwrap();
    std::fs::write(second.join("header"), b.to_json().unwrap()).unwrap();
    assert_eq!(match_profile(&first, "first-password", false).unwrap(), "none");
    std::fs::write(first.join("store.db"), []).unwrap();
    std::fs::write(second.join("store.db"), []).unwrap();
    assert_eq!(
        match_profile(&first, "first-password", false).unwrap(),
        "0".repeat(32)
    );
    assert_eq!(match_profile(&first, "second-password", false).unwrap(), id);
    assert_eq!(
        match_profile(&first, &recovery.to_text(), true).unwrap(),
        id
    );
    assert_eq!(
        match_profile(&first, "wrong-password", false).unwrap(),
        "none"
    );
    assert_eq!(
        match_profile(&first, "not-a-valid-recovery-key", true).unwrap(),
        "none"
    );
    std::fs::write(second.join("header"), a.to_json().unwrap()).unwrap();
    assert_eq!(
        match_profile(&first, "first-password", false).unwrap(),
        "ambiguous"
    );
    std::fs::write(second.join("header"), b"invalid").unwrap();
    assert!(match_profile(&first, "first-password", false).is_err());
}
