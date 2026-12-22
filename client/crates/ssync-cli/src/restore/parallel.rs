use super::*;
use rusqlite::{OpenFlags, OptionalExtension, params};
use ssync_core::Node;
use std::{
    io::Read,
    os::unix::fs::MetadataExt,
    sync::{Mutex, mpsc},
};
use zeroize::Zeroizing;

struct Job {
    dir: File,
    name: String,
    id: String,
}

#[derive(Default)]
struct Counts {
    restored: u64,
    verified: u64,
}

pub(super) fn get(
    state: &State,
    node: Node,
    dir: &File,
    name: &OsStr,
    part: &OsStr,
    options: (usize, bool, u64),
) -> Result<()> {
    let (jobs, resume, start) = options;
    ensure!(
        cursor(state)? == start,
        "local index advanced before restore"
    );
    use rustix::fs::{FlockOperation, flock};
    let _lock = openat(
        rustix::fs::CWD,
        state.dir.join("restore.lock"),
        OFlags::CREATE | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    flock(&_lock, FlockOperation::NonBlockingLockExclusive).context("another restore is active")?;
    absent(dir, name).context("refusing to overwrite existing destination")?;
    let local = state.master()?.local_key();
    let db = ssync_core::open_encrypted(
        &state.dir.join("restore.db"),
        &local,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?
    .context("cannot open restore journal")?;
    drop(local);
    db.execute_batch(
        "PRAGMA synchronous=FULL; CREATE TABLE IF NOT EXISTS restore(
        target BLOB PRIMARY KEY, plan TEXT NOT NULL, stage BLOB NOT NULL) WITHOUT ROWID;",
    )?;
    let plan = format!("{}:{}", node.id, start);
    let target = [identity(dir)?.as_slice(), name.as_bytes()].concat();
    let old: Option<(String, Vec<u8>)> = db
        .query_row(
            "SELECT plan,stage FROM restore WHERE target=?",
            [&target],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let stage = match openat(dir, part, DIR, Mode::empty()) {
        Ok(stage) => {
            ensure!(resume, "restore staging exists; use --resume to continue");
            let stage = File::from(stage);
            ensure!(
                stage.metadata()?.mode() & 0o077 == 0
                    && old.as_ref().is_some_and(|(old_plan, id)| old_plan == &plan
                        && identity(&stage)
                            .is_ok_and(|actual| id.get(..16) == Some(actual.as_slice()))),
                "staging does not match this indexed snapshot and destination"
            );
            stage
        }
        Err(Errno::NOENT) => {
            mkdirat(dir, part, Mode::RWXU)?;
            let stage = File::from(openat(dir, part, DIR, Mode::empty())?);
            mkdirat(&stage, "inflight", Mode::RWXU)?;
            if node.kind == NodeKind::Dir {
                mkdirat(&stage, "payload", Mode::RWXU)?;
            }
            stage.sync_all()?;
            dir.sync_all()?;
            db.execute(
                "INSERT OR REPLACE INTO restore VALUES(?,?,?)",
                params![
                    target,
                    plan,
                    [
                        identity(&stage)?,
                        identity(&File::from(openat(&stage, "inflight", DIR, Mode::empty())?))?
                    ]
                    .concat()
                ],
            )?;
            stage
        }
        Err(e) => return Err(e.into()),
    };
    let scratch = File::from(openat(&stage, "inflight", DIR, Mode::empty())?);
    let ids: Vec<u8> =
        db.query_row("SELECT stage FROM restore WHERE target=?", [&target], |r| {
            r.get(0)
        })?;
    ensure!(
        ids.get(16..) == Some(identity(&scratch)?.as_slice()),
        "restore scratch was replaced"
    );
    // No unfinished bytes are ever in the payload tree. An interrupted
    // worker's private scratch output can be discarded without trusting it.
    for item in rustix::fs::Dir::read_from(&scratch)? {
        let item = item?;
        if !matches!(item.file_name().to_bytes(), b"." | b"..") {
            rustix::fs::unlinkat(&scratch, item.file_name(), AtFlags::empty())?;
        }
    }
    let counts = if node.kind == NodeKind::Dir {
        let root = File::from(openat(&stage, "payload", DIR, Mode::empty())?);
        tree(state, node.id.clone(), &root, &scratch, jobs)?
    } else {
        let verified = restore_one(
            state,
            &scratch,
            Job {
                dir: stage.try_clone()?,
                name: "payload".into(),
                id: node.id.clone(),
            },
        )?;
        Counts {
            restored: u64::from(!verified),
            verified: u64::from(verified),
        }
    };
    ensure!(
        format!("{}:{}", node.id, cursor(state)?) == plan,
        "local index advanced during restore; refusing to publish mixed versions"
    );
    let witnessed = File::from(openat(dir, part, DIR, Mode::empty())?);
    ensure!(
        identity(&witnessed)? == identity(&stage)?,
        "restore staging was replaced"
    );
    stage.sync_all()?;
    rename_new(&stage, "payload".as_ref(), dir, name)?;
    dir.sync_all()?;
    rustix::fs::unlinkat(&stage, "inflight", AtFlags::REMOVEDIR)?;
    rustix::fs::unlinkat(dir, part, AtFlags::REMOVEDIR)?;
    dir.sync_all()?;
    db.execute("DELETE FROM restore WHERE target=?", [&target])?;
    println!(
        "get jobs={jobs} restored={} verified_skipped={}",
        counts.restored, counts.verified
    );
    Ok(())
}

pub(super) fn cursor(state: &State) -> Result<u64> {
    Ok(state
        .store()?
        .query_row("SELECT cursor FROM config", [], |r| r.get(0))?)
}

fn identity(file: &File) -> Result<[u8; 16]> {
    let m = file.metadata()?;
    let mut out = [0; 16];
    out[..8].copy_from_slice(&m.dev().to_be_bytes());
    out[8..].copy_from_slice(&m.ino().to_be_bytes());
    Ok(out)
}

fn verify_existing_staged(state: &State, job: &Job) -> Result<bool> {
    let existing = openat(
        &job.dir,
        job.name.as_str(),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW,
        Mode::empty(),
    );
    match existing {
        Ok(fd) => {
            let mut file = File::from(fd);
            let info = state
                .vault
                .node_source(&job.id)?
                .file
                .context("missing restore file metadata")?;
            let m = file.metadata()?;
            ensure!(
                m.is_file() && m.len() == info.size,
                "staged file does not match expected size/type"
            );
            let mut hasher = Zeroizing::new(blake3::Hasher::new());
            let mut buf = Zeroizing::new(vec![0; 256 * 1024]);
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            let again = file.metadata()?;
            ensure!(
                m.len() == again.len()
                    && m.mtime() == again.mtime()
                    && m.mtime_nsec() == again.mtime_nsec()
                    && m.ctime() == again.ctime()
                    && m.ctime_nsec() == again.ctime_nsec()
                    && info.content_hash == hasher.finalize().as_bytes().as_slice(),
                "staged file failed verification; refusing to overwrite it"
            );
            let st = statat(&job.dir, job.name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
            ensure!(
                (st.st_dev as u64, st.st_ino as u64) == (m.dev(), m.ino()),
                "staged file was replaced"
            );
            Ok(true)
        }
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn write_staged_bytes(dir: &File, name: &OsStr, plain: &[u8]) -> Result<()> {
    let flags = OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut out = File::from(openat(dir, name, flags, Mode::RUSR | Mode::WUSR)?);
    let result = (|| -> Result<()> {
        if !plain.is_empty() {
            out.write_all(plain)?;
        }
        out.sync_all()?;
        Ok(())
    })();
    let finish = (|| -> Result<()> {
        let opened = rustix::fs::fstat(&out)?;
        let now = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            (opened.st_dev, opened.st_ino) == (now.st_dev, now.st_ino),
            "restored file replaced"
        );
        if result.is_err() {
            rustix::fs::unlinkat(dir, name, AtFlags::empty())?;
        }
        Ok(())
    })();
    if let Err(e) = finish {
        let e = match result {
            Err(original) => original.context(format!("cleanup failed: {e:#}")),
            Ok(()) => e,
        };
        return Err(e.context(super::Unverified));
    }
    result
}

fn restore_one(state: &State, scratch: &File, job: Job) -> Result<bool> {
    if verify_existing_staged(state, &job)? {
        return Ok(true);
    }
    let part = hex::encode(ssync_format::random_id()?);
    child_file(state, job.id, scratch, part.as_ref())?;
    rename_new(scratch, part.as_ref(), &job.dir, job.name.as_ref())?;
    job.dir.sync_all()?;
    Ok(false)
}

fn restore_batch(state: &State, scratch: &File, batch: Vec<Job>) -> Result<Counts> {
    let mut counts = Counts::default();
    let mut pending = Vec::with_capacity(batch.len());
    for job in batch {
        if verify_existing_staged(state, &job)? {
            counts.verified += 1;
        } else {
            pending.push(job);
        }
    }
    if pending.is_empty() {
        return Ok(counts);
    }
    let ids: Vec<String> = pending.iter().map(|j| j.id.clone()).collect();
    let prefetched = if pending.len() >= 2 {
        state.vault.read_small_files_batch(&ids)?
    } else {
        vec![None; pending.len()]
    };
    for (job, maybe_plain) in pending.into_iter().zip(prefetched) {
        let part = hex::encode(ssync_format::random_id()?);
        if let Some(plain) = maybe_plain {
            write_staged_bytes(scratch, part.as_ref(), &plain)?;
        } else {
            child_file(state, job.id, scratch, part.as_ref())?;
        }
        rename_new(scratch, part.as_ref(), &job.dir, job.name.as_ref())?;
        counts.restored += 1;
    }
    Ok(counts)
}

const RESTORE_BATCH_FILES: usize = 128;
const SMALL_RESTORE_MAX_BYTES: u64 = 64 * 1024;

fn tree(state: &State, id: String, root: &File, scratch: &File, jobs: usize) -> Result<Counts> {
    struct CheckedDir {
        dir: File,
        expected: std::collections::HashSet<String>,
    }
    let small_batch_cap = (RESTORE_BATCH_FILES / jobs.max(1)).clamp(8, RESTORE_BATCH_FILES);

    std::thread::scope(|scope| {
        let (send, recv) = mpsc::sync_channel::<Vec<Job>>(jobs * 2);
        let recv = std::sync::Arc::new(Mutex::new(recv));
        let (done_send, done) = mpsc::channel::<Result<Counts>>();
        for _ in 0..jobs {
            let recv = recv.clone();
            let done = done_send.clone();
            scope.spawn(move || {
                loop {
                    let batch = recv.lock().expect("restore queue poisoned").recv();
                    let Ok(batch) = batch else { break };
                    let result = restore_batch(state, scratch, batch);
                    let is_err = result.is_err();
                    if done.send(result).is_err() || is_err {
                        break;
                    }
                }
            });
        }
        drop(done_send);

        let mut counts = Counts::default();
        let mut work = Frontier::new(id);
        let mut checked_dirs: Vec<CheckedDir> = Vec::new();
        let mut current_batch: Vec<Job> = Vec::with_capacity(RESTORE_BATCH_FILES);
        let mut outstanding_batches = 0usize;

        let collect_one = |outstanding: &mut usize, counts: &mut Counts| -> Result<()> {
            let batch_counts = done.recv()??;
            counts.restored += batch_counts.restored;
            counts.verified += batch_counts.verified;
            *outstanding -= 1;
            Ok(())
        };

        let walk_result = (|| -> Result<()> {
            while let Some((id, parent)) = work.pop() {
                let mut dir = root.try_clone()?;
                for name in &work.relative(parent) {
                    dir = openat(&dir, name, DIR, Mode::empty())?.into();
                }
                let mut expected = std::collections::HashSet::new();
                browse::children(&state.vault, &id, |node| {
                    ensure!(
                        ssync_format::is_valid_name(&node.name)
                            && !matches!(node.display_name.as_str(), "" | "." | "..")
                            && !node.display_name.contains(['/', '\0']),
                        "unsafe restore name"
                    );
                    let name = node.display_name;
                    ensure!(
                        expected.insert(name.clone()),
                        "colliding names in restore staging"
                    );
                    if node.kind == NodeKind::Dir {
                        match mkdirat(&dir, name.as_str(), Mode::RWXU) {
                            Ok(()) | Err(Errno::EXIST) => (),
                            Err(e) => return Err(e.into()),
                        }
                        drop(openat(&dir, name.as_str(), DIR, Mode::empty())?);
                        work.push(parent, &name, node.id);
                    } else {
                        let job = Job {
                            dir: dir.try_clone()?,
                            name,
                            id: node.id,
                        };
                        if node.size > SMALL_RESTORE_MAX_BYTES {
                            send.send(vec![job])?;
                            outstanding_batches += 1;
                            if outstanding_batches >= jobs * 3 {
                                collect_one(&mut outstanding_batches, &mut counts)?;
                            }
                        } else {
                            current_batch.push(job);
                            if current_batch.len() >= small_batch_cap {
                                let batch = std::mem::replace(
                                    &mut current_batch,
                                    Vec::with_capacity(small_batch_cap),
                                );
                                send.send(batch)?;
                                outstanding_batches += 1;
                                if outstanding_batches >= jobs * 3 {
                                    collect_one(&mut outstanding_batches, &mut counts)?;
                                }
                            }
                        }
                    }
                    Ok(())
                })?;
                checked_dirs.push(CheckedDir { dir, expected });
            }
            if !current_batch.is_empty() {
                send.send(current_batch)?;
                outstanding_batches += 1;
            }
            Ok(())
        })();

        drop(send);
        if let Err(e) = walk_result {
            while outstanding_batches != 0 {
                let _ = done.recv();
                outstanding_batches -= 1;
            }
            return Err(e);
        }
        while outstanding_batches != 0 {
            collect_one(&mut outstanding_batches, &mut counts)?;
        }

        // Verify directory contents and coalesce directory fsyncs to 1 per directory
        // instead of 1 per restored file.
        for mut checked in checked_dirs {
            for entry in rustix::fs::Dir::read_from(&checked.dir)? {
                let entry = entry?;
                let name = entry.file_name().to_bytes();
                if !matches!(name, b"." | b"..") {
                    ensure!(
                        checked.expected.remove(std::str::from_utf8(name)?),
                        "unexpected entry in restore staging"
                    );
                }
            }
            ensure!(
                checked.expected.is_empty(),
                "missing or colliding names in restore staging"
            );
            checked.dir.sync_all()?;
        }
        Ok(counts)
    })
}
