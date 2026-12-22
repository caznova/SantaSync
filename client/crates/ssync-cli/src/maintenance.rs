use crate::{
    browse,
    cli::{Folder, GcAction},
    state::{Settings, State},
};
use anyhow::{Context, Result, bail, ensure};
use ssync_core::{
    CancelToken, GcInspection, GcSweepOutcome, NodeKind, PublishOutcome,
    folder_sync::{FolderSyncEngine, Selection, sync_two_way},
};
use ssync_net::Remote;
use std::{
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub fn folder(state: &State, folder: Folder, interval: Option<u64>) -> Result<()> {
    // Refresh before resolving an explicitly selected remote destination.
    let indexed = state.sync_now()?;
    ensure!(
        indexed.rejected_records == 0,
        "one or more log records rejected"
    );
    let remote = browse::resolve(&state.vault, &folder.to)?;
    ensure!(
        remote.kind == NodeKind::Dir,
        "folder sync destination must be a vault directory"
    );
    let selection = Selection::new(&folder.include, &folder.exclude)?;
    let engine = if folder.two_way {
        None
    } else {
        Some(FolderSyncEngine::open(
            &state.vault,
            &folder.local_dir,
            &remote.id,
            selection.clone(),
        )?)
    };
    let cancel = Arc::new(CancelToken::new());
    let stopping = Arc::new(AtomicBool::new(false));
    if interval.is_some() {
        let signal_cancel = cancel.clone();
        let signal_stopping = stopping.clone();
        ctrlc::set_handler(move || {
            signal_stopping.store(true, Ordering::Release);
            signal_cancel.cancel();
        })
        .context("could not install watch interrupt handler")?;
    }
    let result = (|| -> Result<()> {
        loop {
            if stopping.load(Ordering::Acquire) {
                return Ok(());
            }
            let line = match &engine {
                Some(engine) => match engine.sync_once(&cancel) {
                    Ok(r) => format!(
                        "folder added={} edited={} renamed={} deleted={} unchanged={} dirs_created={} dirs_removed={}",
                        r.added,
                        r.edited,
                        r.renamed,
                        r.deleted,
                        r.unchanged,
                        r.directories_created,
                        r.directories_removed
                    ),
                    Err(ssync_core::SsyncError::Cancelled) if stopping.load(Ordering::Acquire) => {
                        return Ok(());
                    }
                    Err(e) => return Err(e.into()),
                },
                None => {
                    match sync_two_way(
                        &state.vault,
                        &folder.local_dir,
                        &remote.id,
                        &selection,
                        &cancel,
                    ) {
                        Ok(r) => format!(
                            "two-way uploaded_added={} uploaded_edited={} downloaded_added={} downloaded_edited={} local_deleted={} remote_trashed={} conflicts_preserved={} unchanged={}",
                            r.uploaded_added,
                            r.uploaded_edited,
                            r.downloaded_added,
                            r.downloaded_edited,
                            r.local_deleted,
                            r.remote_trashed,
                            r.conflicts_preserved,
                            r.unchanged
                        ),
                        Err(ssync_core::SsyncError::Cancelled)
                            if stopping.load(Ordering::Acquire) =>
                        {
                            return Ok(());
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            };
            println!("{line}");
            std::io::stdout().flush()?;
            let Some(seconds) = interval else {
                return Ok(());
            };
            // Poll the stop flag so watch never leaves the engine live or holds
            // the process open for the full configured interval after SIGINT.
            for _ in 0..seconds.saturating_mul(10) {
                if stopping.load(Ordering::Acquire) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    })();
    if interval.is_some()
        && let Some(engine) = engine
    {
        engine.close();
    }
    result
}

pub fn checkpoint(state: &State) -> Result<()> {
    crate::sync(state)?;
    let outcome = state.vault.publish_checkpoint_typed()?;
    println!("checkpoint {outcome:?}");
    ensure!(
        matches!(
            outcome,
            PublishOutcome::Published { .. }
                | PublishOutcome::Superseded { .. }
                | PublishOutcome::Empty
        ),
        "checkpoint not published"
    );
    Ok(())
}

pub fn compact(state: &State) -> Result<()> {
    let report = state.vault.compact_local_store()?;
    println!(
        "compact bytes_before={} bytes_after={} reclaimed_bytes={} pruned_frames={}",
        report.bytes_before, report.bytes_after, report.reclaimed_bytes, report.pruned_frames
    );
    Ok(())
}

pub fn gc(state: &State, action: Option<GcAction>) -> Result<()> {
    let v = &state.vault;
    let report = match action.unwrap_or(GcAction::Preview) {
        GcAction::Preview => {
            println!("gc preview {:?}", v.gc_live_preview()?);
            return Ok(());
        }
        GcAction::Pending => {
            if let Some(p) = v.gc_declare_pending()? {
                println!(
                    "gc pending manifest={} request={} head={}",
                    p.manifest, p.request_id, p.head
                );
            } else {
                println!("gc no pending declaration");
            }
            return Ok(());
        }
        GcAction::Plan { for_sweep } => {
            crate::sync(state)?;
            if for_sweep {
                v.gc_declare_for_sweep()?
            } else {
                v.gc_declare()?
            }
        }
        GcAction::Sweep {
            plan,
            manifest_digest,
        } => {
            crate::sync(state)?;
            let outcome = match (plan, manifest_digest) {
                (Some(p), Some(m)) => v.gc_sweep_plan(&p, &m, None)?,
                _ => v.gc_declare_and_sweep()?,
            };
            match outcome {
                GcSweepOutcome::Swept(r) => {
                    println!(
                        "gc sweep plan={} manifest_digest={} request={} head={} declared_ids={} reclaimed_ids={} reclaimed_bytes={}",
                        r.plan,
                        r.manifest_digest,
                        r.request_id,
                        r.head,
                        r.declared_ids,
                        r.reclaimed_ids,
                        r.reclaimed_bytes
                    );
                    return Ok(());
                }
                GcSweepOutcome::NotSweepable {
                    plan,
                    manifest_digest,
                    reason,
                    not_before,
                    candidate_count,
                    candidate_bytes,
                } => {
                    println!(
                        "gc not_sweepable plan={} manifest_digest={} reason={} not_before={} candidates={} candidate_bytes={}",
                        plan,
                        manifest_digest.as_deref().unwrap_or("none"),
                        reason.as_deref().unwrap_or("unknown"),
                        not_before.map_or_else(|| "none".into(), |t| t.to_string()),
                        candidate_count,
                        candidate_bytes
                    );
                    bail!(
                        "GC plan {} is not yet sweepable (reason: {})",
                        plan,
                        reason.as_deref().unwrap_or("unknown")
                    );
                }
                GcSweepOutcome::Unsupported => {
                    bail!("server does not support physical GC sweep (enable --enable-gc --enable-gc-sweep)")
                }
                GcSweepOutcome::NotCurrent => {
                    bail!("local catalog is empty or not current; run sync first")
                }
            }
        }
        GcAction::Retry { manifest, request } => {
            let pending = v
                .gc_declare_pending()?
                .context("no pending GC declaration")?;
            ensure!(
                pending.manifest == manifest && pending.request_id == request,
                "pending GC identity differs from requested retry"
            );
            v.gc_declare_retry_if_current(pending)?
        }
    };
    match report {
        GcInspection::Done(r) => {
            println!(
                "gc plan={} manifest={} manifest_digest={} sweepable={} request={} head={} live_ids={} candidates={} candidate_bytes={}",
                r.plan,
                r.manifest,
                r.status.manifest_digest.as_deref().unwrap_or("none"),
                r.status.sweepable,
                r.request_id,
                r.head,
                r.declared_ids,
                r.candidate_count,
                r.candidate_bytes
            );
            Ok(())
        }
        GcInspection::Unsupported => bail!("server or credential does not support GC plans"),
        GcInspection::NotCurrent => bail!("local catalog is not current; run sync first"),
    }
}

pub fn scrub_status(settings: &Settings) -> Result<()> {
    let (remote, stop) = settings.remote()?;
    let stats = match remote.stats() {
        Ok(stats) => stats,
        Err(_) if stop.is_interrupted() => bail!("scrub status interrupted"),
        Err(e) => return Err(e.into()),
    };
    ensure!(!stop.is_interrupted(), "scrub status interrupted");
    println!(
        "scrub last_scrub_ms={} corrupt_count={}",
        stats
            .last_scrub_ms
            .map_or_else(|| "unavailable".into(), |n| n.to_string()),
        stats
            .scrub_corrupt_count
            .map_or_else(|| "unavailable".into(), |n| n.to_string())
    );
    Ok(())
}
