//! Offline only. Do not use the startup/recovery paths: those create files,
//! clean tmp, and may preserve and cut a torn journal tail.
use std::{
    fmt::Display,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
mod mounts;

use anyhow::{Context, Result, ensure};

use crate::{
    blobs::{Id, MAX},
    parse_id,
};

struct Counts {
    blobs: u64,
    bytes: u64,
    head: u64,
    problems: u64,
    progress: Instant,
    output_failed: bool,
}

type Report = Mutex<Counts>;

fn problem(report: &Report, message: impl Display) {
    let mut counts = report.lock().unwrap();
    counts.problems += 1;
    if !counts.output_failed {
        counts.output_failed = writeln!(
            io::stdout().lock(),
            "problem: {}",
            message.to_string().escape_debug()
        )
        .is_err();
    }
}

fn regular(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "expected a regular file: {}",
        path.display()
    );
    Ok(())
}

fn hash_blob(path: PathBuf, id: Id, report: &Report) {
    let result = (|| -> io::Result<_> {
        let mut f = File::open(&path)?;
        let mut hash = blake3::Hasher::new();
        let len = io::copy(&mut f, &mut hash)?;
        Ok((len, hash.finalize()))
    })();
    match result {
        Err(e) => problem(report, format!("{}: {e}", path.display())),
        Ok((len, hash)) => {
            if !(1..=MAX).contains(&len) {
                problem(
                    report,
                    format!("{}: size {len} out of range", path.display()),
                );
            }
            if hash.as_bytes() != &id {
                problem(report, format!("{}: hash mismatch", path.display()));
            }
            let mut c = report.lock().unwrap();
            c.blobs += 1;
            c.bytes += len;
            if c.progress.elapsed() >= Duration::from_secs(5) {
                c.output_failed |= writeln!(
                    io::stderr().lock(),
                    "hashing blobs={} bytes={}",
                    c.blobs,
                    c.bytes
                )
                .is_err();
                c.progress = Instant::now();
            }
        }
    }
}

// At most three open iterators and a bounded queue, even if all files are in
// the same shard. Never descend into an unexpected directory or follow links.
fn walk(
    path: &Path,
    prefix: &[u8],
    tx: &mpsc::SyncSender<(PathBuf, Id)>,
    report: &Report,
) -> Result<()> {
    ensure!(fs::symlink_metadata(path)?.is_dir(), "not a directory");
    for entry in fs::read_dir(path)? {
        ensure!(!report.lock().unwrap().output_failed, "output closed");
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                problem(report, format!("{}: {e}", path.display()));
                continue;
            }
        };
        let path = entry.path();
        let inspect = || -> Result<()> {
            if crate::blobs::dot_file(&entry)? {
                writeln!(io::stderr().lock(), "note: skipping {}", path.display())?;
                return Ok(());
            }
            let name = entry.file_name();
            let name = name.to_str().context("invalid filename")?;
            let kind = entry.file_type()?;
            if prefix.len() == 2 {
                let marked = name.strip_suffix(".bad");
                let id: Id = parse_id(marked.unwrap_or(name))
                    .ok()
                    .context("invalid blob name")?;
                ensure!(kind.is_file(), "not a regular blob");
                if !id.starts_with(prefix) {
                    problem(report, format!("{}: misplaced blob", path.display()));
                }
                if marked.is_some() {
                    problem(
                        report,
                        format!("{}: blob waiting for repair", path.display()),
                    );
                    return Ok(());
                }
                tx.send((path.clone(), id))
                    .context("hash workers stopped")?;
            } else {
                let [shard] = parse_id(name).ok().context("invalid shard name")?;
                ensure!(kind.is_dir(), "not a shard directory");
                let mut next = prefix.to_vec();
                next.push(shard);
                walk(&path, &next, tx, report)?;
            }
            Ok(())
        };
        if let Err(e) = inspect() {
            problem(report, format!("{}: {e}", path.display()));
        }
    }
    Ok(())
}

fn blobs(root: &Path, report: &Report) -> Result<()> {
    let n = thread::available_parallelism()
        .map_or(2, usize::from)
        .clamp(2, 8);
    writeln!(io::stderr().lock(), "checking blobs ({n} hashing threads)")?;
    let (tx, rx) = mpsc::sync_channel(n * 2);
    let rx = Arc::new(Mutex::new(rx));
    thread::scope(|scope| {
        for _ in 0..n {
            let rx = rx.clone();
            scope.spawn(move || {
                while !report.lock().unwrap().output_failed {
                    let item = rx.lock().unwrap().recv();
                    let Ok((path, id)) = item else {
                        break;
                    };
                    hash_blob(path, id, report);
                }
            });
        }
        drop(rx);
        if let Err(e) = walk(&root.join("blobs"), &[], &tx, report) {
            problem(report, format!("blobs: {e}"));
        }
        drop(tx);
    });
    ensure!(!report.lock().unwrap().output_failed, "output closed");
    Ok(())
}

fn journal(root: &Path, report: &Report) -> Result<()> {
    let path = root.join("journal");
    regular(&path)?;
    let scan = crate::journal::scan(&File::open(path)?)?;
    report.lock().unwrap().head = scan.index.head();
    match scan.end {
        crate::journal::End::Clean => (),
        crate::journal::End::Tail(n) => writeln!(
            io::stdout().lock(),
            "note: journal tail at offset {} ({n} bytes)",
            scan.good
        )?,
        crate::journal::End::Refuse(why) => anyhow::bail!("at offset {}: {why}", scan.good),
    }
    Ok(())
}

pub fn verify(root: &Path) -> bool {
    verify_with_options(root, false)
}

pub fn verify_with_options(root: &Path, source_stopped: bool) -> bool {
    let scratch = (|| -> Result<_> {
        let temp = std::env::temp_dir().canonicalize()?;
        let data = crate::directory::identity(root)?;
        for parent in temp.ancestors() {
            ensure!(
                crate::directory::identity(parent)? != data,
                "temporary directory inside data directory"
            );
        }
        #[cfg(target_os = "linux")]
        mounts::check(root, &temp)?;
        Ok(temp)
    })();
    let _temp = match scratch {
        Ok(temp) => temp,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "verify refused: {e}");
            return false;
        }
    };
    let report = Mutex::new(Counts {
        blobs: 0,
        bytes: 0,
        head: 0,
        problems: 0,
        progress: Instant::now(),
        output_failed: false,
    });
    let check = || -> Result<()> {
        let guard = crate::directory::offline_lock(
            root,
            crate::directory::OfflineMode::Verify { source_stopped },
        )?;
        crate::directory::check_shape(root)?;
        blobs(root, &report)?;
        let packed = crate::packfile::scan::verify(root, guard.clone_locked_root()?, |len| {
            let mut counts = report.lock().unwrap();
            counts.blobs += 1;
            counts.bytes += len;
        });
        if let Err(e) = packed {
            problem(&report, format!("packs: {e:#}"));
        }
        journal(root, &report).context("journal")?;
        let ckpt = root.join("checkpoints").join("current");
        match fs::symlink_metadata(&ckpt) {
            Err(_) => (),
            Ok(m) if !m.is_file() => {
                problem(&report, "checkpoint: current is not a regular file");
            }
            Ok(_) => {
                if let Err(e) = crate::checkpoint::verify_file(&ckpt) {
                    problem(&report, format!("checkpoint: {e:#}"));
                }
            }
        }
        Ok(())
    };
    if let Err(e) = check() {
        problem(&report, format!("{e:#}"));
    }
    let c = report.into_inner().unwrap();
    !c.output_failed
        && writeln!(
            io::stdout().lock(),
            "verified blobs={} bytes={} log_head={} problems={}",
            c.blobs,
            c.bytes,
            c.head,
            c.problems
        )
        .is_ok()
        && c.problems == 0
}
