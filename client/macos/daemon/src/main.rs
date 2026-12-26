#![forbid(unsafe_code)]
mod commit;
#[cfg(feature = "dial-test-fixture")]
mod dial_test_fixture;
#[cfg(test)]
mod durable_lane_tests;
mod error;
mod events;
mod folder_sync;
mod mount;
mod nfs;
mod rpc;
mod staging;
mod state;
mod sync_loop;
mod upload_cooldown;
#[cfg(test)]
mod vfs_tests;
use anyhow::Result;
use clap::Parser;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::{self, BufRead, Read},
    path::PathBuf,
};
use zeroize::{Zeroize, Zeroizing};
#[derive(Parser)]
struct Args {
    /// Private encrypted vault state (default: ~/Library/Application Support/sSync).
    #[arg(long)]
    state_dir: Option<PathBuf>,
}
#[derive(Deserialize)]
struct Request {
    id: u64,
    method: String,
    params: Value,
}
impl Drop for Request {
    fn drop(&mut self) {
        wipe(&mut self.params);
    }
}
fn wipe(v: &mut Value) {
    match v {
        Value::String(s) => s.zeroize(),
        Value::Object(m) => m.values_mut().for_each(wipe),
        Value::Array(a) => a.iter_mut().for_each(wipe),
        _ => (),
    }
}
enum End {
    Eof,
    Finished,
    Shutdown,
}
fn input(sender: std::sync::mpsc::SyncSender<Zeroizing<Vec<u8>>>) -> Result<()> {
    let mut stdin = io::stdin().lock();
    loop {
        let mut line = Zeroizing::new(Vec::new());
        let n = stdin.by_ref().take(1 << 20).read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        if n == 1 << 20 && !line.ends_with(b"\n") {
            stdin.skip_until(b'\n')?;
            line.zeroize();
        }
        // Bound queued request data with backpressure so legitimate UI bursts
        // (such as thumbnails/previews) never look like pipe EOF.
        if sender.send(line).is_err() {
            break;
        }
    }
    Ok(())
}
fn reply(id: u64, result: Result<Value>) -> Result<()> {
    let mut out = json!({"id":id,"ok":result.is_ok()});
    match result {
        Ok(v) => out["result"] = v,
        Err(e) => out["error"] = error::safe(&e),
    }
    #[cfg(test)]
    if durable_lane_tests::capture_reply(&out) {
        wipe(&mut out);
        return Ok(());
    }
    let sent = events::send(&out);
    wipe(&mut out);
    Ok(sent?)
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
    #[cfg(test)]
    durable_lane_tests::after_end(lane);
    if lane.is_retired() {
        return Ok(());
    }
    match result {
        Ok((jobs, _core_done)) => {
            let newly_done = add_newly_done(&mut p.seen_done, &jobs);
            if newly_done > 0 {
                worker.note_catalog_changed();
            }
            let result = Ok(json!({"done":p.done.saturating_add(newly_done),"jobs":jobs.clone()}));
            lane.finish(p.reply_id, || {
                events::event("durable_transfers_changed", json!({"jobs":jobs}));
                reply(p.reply_id, result)
            })
        }
        Err(_) if interrupted => {
            match lane.local(|| rpc::durable::jobs(worker)) {
                Ok(jobs) => {
                    let newly_done = add_newly_done(&mut p.seen_done, &jobs);
                    if newly_done > 0 {
                        worker.note_catalog_changed();
                    }
                    p.done = p.done.saturating_add(newly_done);
                    lane.park(p.reply_id, p.max, p.seen_done, p.done);
                    Ok(())
                }
                Err(e) => {
                    // Retirement can win after end() reported an interruption.
                    // Settle this run, but keep draining queued control replies.
                    lane.finish(p.reply_id, || reply(p.reply_id, Err(e)))
                }
            }
        }
        Err(e) => {
            let result = Err(e);
            lane.finish(p.reply_id, || {
                worker.observe(&result);
                rpc::durable::changed(worker);
                reply(p.reply_id, result)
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
fn durable_lane(
    worker: rpc::Daemon,
    lane: rpc::durable::DurableLane,
    lines: std::sync::mpsc::Receiver<Request>,
) -> Result<()> {
    for r in lines {
        if lane.is_retired() {
            // Reserved runs belong to retire()/finish(); queued controls do not.
            if r.method != "transfer_run_queue" {
                reply(r.id, Err(ssync_core::SsyncError::Cancelled.into()))?;
            }
            continue;
        }
        if r.method == "transfer_run_queue" {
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
                    lane.finish(r.id, || reply(r.id, Err(e)))?;
                }
            }
        } else {
            let result = lane.local(|| rpc::durable::call(&worker, &r.method, &r.params));
            reply(r.id, result)?;
            lane.settled();
            if let Some(p) = lane.take_parked() {
                drive(&worker, &lane, p)?;
            }
        }
    }
    Ok(())
}

fn forward_durable(
    worker: &rpc::Daemon,
    sender: &mut Option<(rpc::durable::DurableLane, std::sync::mpsc::Sender<Request>)>,
    r: Request,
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
        return reply(r.id, Err(e));
    }
    let lane = worker.durable_lane();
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
        return reply(r.id, Err(e));
    }
    #[cfg(test)]
    durable_lane_tests::before_send(&lane);
    let id = r.id;
    let is_run = r.method == "transfer_run_queue";
    if sender.as_ref().unwrap().1.send(r).is_err() {
        *sender = None;
        if let Some(run_id) = lane.retire() {
            reply(run_id, Err(ssync_core::SsyncError::Cancelled.into()))?;
        }
        if !is_run {
            reply(id, Err(ssync_core::SsyncError::Cancelled.into()))?;
        }
    }
    Ok(())
}

fn dispatch(
    d: &mut rpc::Daemon,
    lines: std::sync::mpsc::Receiver<Zeroizing<Vec<u8>>>,
) -> Result<End> {
    use std::sync::mpsc;
    // A single FIFO worker preserves request order and bounds preview memory. Lock
    // bypasses outstanding browse/download/probe work, but not an earlier unlock,
    // mount or import. No subsequent unlock can overtake the interrupted request.
    type Job = (Request, Option<mpsc::Sender<()>>, Option<rpc::TransferJob>);
    let (tx, rx) = mpsc::sync_channel::<Job>(256);
    let mut worker = d.clone();
    #[cfg(test)]
    let schedule = durable_lane_tests::dispatch_schedule();
    #[cfg(test)]
    let worker_schedule = schedule.clone();
    let handle = std::thread::spawn(move || -> Result<()> {
        let mut durable = None;
        for (mut r, barrier, transfer) in rx {
            if matches!(
                r.method.as_str(),
                "transfer_enqueue"
                    | "transfer_run_queue"
                    | "transfer_cancel"
                    | "transfer_resume"
                    | "transfer_remove"
            ) {
                #[cfg(test)]
                if let Some(schedule) = &worker_schedule {
                    schedule.before_forward(&worker, &mut durable);
                }
                forward_durable(&worker, &mut durable, r)?;
                continue;
            }
            #[cfg(feature = "dial-test-fixture")]
            if r.method == "managed_sweep_confirm" {
                dial_test_fixture::arm()?;
            }
            let result = match transfer {
                Some(job) if r.method == "export_nodes" => worker.export_nodes(&r.params, &job),
                Some(job) => worker.upload_file(&r.params, &job),
                None => worker.call(&r.method, &mut r.params),
            };
            worker.observe(&result);
            reply(r.id, result)?;
            drop(barrier);
        }
        Ok(())
    });
    let mut barrier: Option<mpsc::Receiver<()>> = None;
    for line in lines {
        let request = serde_json::from_slice::<Request>(&line);
        drop(line);
        let Ok(mut r) = request else {
            reply(0, Err(error::invalid()))?;
            continue;
        };
        if matches!(
            r.method.as_str(),
            "cancel_upload" | "cancel_export" | "set_transfer_limits"
        ) {
            reply(r.id, d.call(&r.method, &mut r.params))?;
            continue;
        }
        if matches!(r.method.as_str(), "lock" | "shutdown") {
            d.set_locking(true);
            d.cancel_all()?;
            #[cfg(test)]
            if let Some(schedule) = &schedule {
                schedule.after_cancel();
            }
            if let Some(done) = barrier.take() {
                let _ = done.recv();
            }
            let result = d.call(&r.method, &mut r.params);
            d.set_locking(false);
            let quit = r.method == "shutdown" && result.is_ok();
            reply(r.id, result)?;
            if quit {
                return Ok(End::Shutdown);
            }
            continue;
        }
        let interruptible = matches!(
            r.method.as_str(),
            "status"
                | "storage_stats"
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
                | "gc_declare_retry"
                | "managed_sweep_preview"
                | "managed_sweep_cancel"
                | "managed_sweep_confirm"
                | "export_file"
                | "list_pins"
                | "pin_download_step"
                | "update_connection"
                | "transfer_policy_block"
                // Background observations and session-local focus are still FIFO
                // ordered, but must not fence lock behind a stalled probe. Their
                // unlocked checks reject queued work after lock; a successor
                // unlock cannot overtake them on this worker.
                | "set_network_class"
                | "transfer_list"
                | "active_folder"
                | "set_active_folder"
        );
        let fence = (!interruptible).then(mpsc::channel);
        let (ack, wait) = fence.unzip();
        // Enroll before enqueueing: a cancel in the very next input line cannot race startup.
        let transfer = if matches!(r.method.as_str(), "upload_file" | "export_nodes") {
            match d.register_transfer(&r.params, r.method == "export_nodes") {
                Ok(job) => Some(job),
                Err(e) => {
                    reply(r.id, Err(e))?;
                    continue;
                }
            }
        } else {
            None
        };
        match tx.try_send((r, ack, transfer)) {
            Ok(()) => {
                if wait.is_some() {
                    barrier = wait;
                }
            }
            Err(mpsc::TrySendError::Full((r, _, _))) => {
                reply(r.id, Err(ssync_core::SsyncError::Cancelled.into()))?
            }
            Err(mpsc::TrySendError::Disconnected(_)) => anyhow::bail!("RPC worker stopped"),
        }
    }
    drop(tx);
    handle
        .join()
        .map_err(|_| anyhow::anyhow!("RPC worker stopped"))??;
    Ok(End::Finished)
}
fn run() -> Result<()> {
    let path = Args::parse()
        .state_dir
        .or_else(|| std::env::home_dir().map(|p| p.join("Library/Application Support/sSync")))
        .ok_or_else(error::invalid)?;
    let guard = rpc::Daemon::open(&path)?;
    let mut worker = guard.clone();
    let (sender, lines) = std::sync::mpsc::sync_channel(512);
    let (end, signal) = std::sync::mpsc::channel();
    let eof = end.clone();
    std::thread::spawn(move || {
        let _ = input(sender);
        let _ = eof.send(End::Eof);
    });
    std::thread::spawn(move || {
        let _ = end.send(dispatch(&mut worker, lines).unwrap_or(End::Finished));
    });
    match signal.recv()? {
        End::Shutdown => Ok(()),
        End::Eof => {
            // Drain already-completed replies, but never let a blocked probe or
            // import keep an orphan mount alive after the app disconnects.
            if matches!(
                signal.recv_timeout(std::time::Duration::from_millis(25)),
                Ok(End::Shutdown)
            ) {
                return Ok(());
            }
            guard.cleanup(true)
        }
        End::Finished => guard.cleanup(true),
    }
}
fn main() {
    if run().is_err() {
        eprintln!("ssync-mac-daemon: could not complete operation");
        std::process::exit(1)
    }
}
