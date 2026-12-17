use crate::{
    browse,
    cli::{Folder, GcAction},
    state::{Settings, State},
};
use anyhow::{Context, Result, bail, ensure};
use ssync_core::{
    CancelToken, GcInspection, NodeKind, PublishOutcome,
    folder_sync::{FolderSyncEngine, Selection},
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
    let engine = FolderSyncEngine::open(&state.vault, &folder.local_dir, &remote.id, selection)?;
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
            match engine.sync_once(&cancel) {
                Ok(r) => {
                    println!(
                        "folder added={} edited={} renamed={} deleted={} unchanged={} dirs_created={} dirs_removed={}",
                        r.added,
                        r.edited,
                        r.renamed,
                        r.deleted,
                        r.unchanged,
                        r.directories_created,
                        r.directories_removed
                    );
                    std::io::stdout().flush()?;
                }
                Err(ssync_core::SsyncError::Cancelled) if stopping.load(Ordering::Acquire) => {
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            }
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
    if interval.is_some() {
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
        GcAction::Plan => {
            crate::sync(state)?;
            v.gc_declare()?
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
                "gc plan={} manifest={} request={} head={} live_ids={} candidates={} candidate_bytes={}",
                r.plan,
                r.manifest,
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
