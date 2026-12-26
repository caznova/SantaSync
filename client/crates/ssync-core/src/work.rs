//! A writer may take the encrypted connection, never the session mutex, for
//! vault-sized work. Foreground reads use committed WAL snapshots.
use super::*;
use ssync_format::Hash;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct WriterFence {
    owner: std::thread::ThreadId,
    // Only the writer takes exclusive ownership. Concurrent closers join
    // shared, so a joiner cannot be mistaken for the retired writer.
    pub(super) closed: std::sync::RwLock<()>,
}
impl WriterFence {
    pub fn held_by_caller(&self) -> bool {
        self.owner == std::thread::current().id()
            && matches!(
                self.closed.try_read(),
                Err(std::sync::TryLockError::WouldBlock)
            )
    }
}
#[test]
fn a_joiner_does_not_become_the_writer() {
    let fence = WriterFence {
        owner: std::thread::current().id(),
        closed: Default::default(),
    };
    // The writer has finished. A locker acquiring the retired fence may be
    // descheduled before it drops the mutex; another lock from the former
    // writer thread must still join, not report callback reentry.
    std::thread::scope(|s| {
        let (joined, joining) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel();
        let f = &fence;
        s.spawn(move || {
            let _join = f.closed.read().unwrap();
            joined.send(()).unwrap();
            held.recv().unwrap();
        });
        joining.recv().unwrap();
        let reentry = fence.held_by_caller();
        release.send(()).unwrap();
        assert!(!reentry, "waiter mistaken for the active writer");
    });
}
pub(super) struct Active {
    pub(super) fence: Arc<WriterFence>,
    stop: Arc<AtomicBool>,
    interrupt: rusqlite::InterruptHandle,
}
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Credit {
    Used(Hash),
    Verified(u64, usize),
    Thumbnail(u64, usize),
}
impl Credit {
    pub(super) fn apply(&self, db: &Connection, root: &File, time: i64) -> Result<()> {
        match self {
            Self::Used(id) => blobs::record_use(db, root, id, time)?,
            Self::Verified(seq, op) => {
                db.prepare_cached("INSERT OR IGNORE INTO verified VALUES(?,?)")?
                    .execute(params![seq, op])?;
            }
            Self::Thumbnail(seq, op) => {
                db.prepare_cached("INSERT OR IGNORE INTO verified_thumbs VALUES(?,?)")?
                    .execute(params![seq, op])?;
            }
        }
        Ok(())
    }
}
#[derive(Default)]
pub(super) struct Effects(std::collections::BTreeMap<Credit, i64>);
impl Effects {
    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.0.len()
    }
    fn apply(self, vault: &Vault, writer: &mut Disk, stop: &AtomicBool) -> Result<()> {
        let mut entries = self.0.into_iter().peekable();
        while entries.peek().is_some() {
            let tx = writer.db.transaction()?;
            for (key, time) in entries.by_ref().take(128) {
                check(stop)?;
                key.apply(&tx, &writer.cache_fd, time)?;
            }
            tx.commit()?;
            if entries.peek().is_some() {
                vault.maintain_wal(writer, Job::Mutation, stop)?;
            }
        }
        Ok(())
    }
}
impl Active {
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Release);
        self.interrupt.interrupt();
    }
}
// PASSIVE limits lock waits, not the number of frames SQLite may backfill.
// Only try recycling on a cache hit while the entire WAL fits this budget.
const READ_WAL_BUDGET: u64 = 32 << 20;
fn wal_bytes(disk: &Disk) -> Result<u64> {
    Ok(leaf(&side_path(&disk.index_path, "-wal"))?.map_or(0, |m| m.len()))
}
#[derive(Clone, Copy)]
pub(super) enum Job {
    Mutation,
    Credit { required: bool },
}
impl Job {
    fn result(self, r: Result<()>) -> Result<()> {
        match (self, r) {
            (Self::Credit { required: false }, Err(SsyncError::NoSpace | SsyncError::Io(_))) => {
                Ok(())
            }
            (_, r) => r,
        }
    }
}
pub(super) fn check(stop: &AtomicBool) -> Result<()> {
    if stop.load(Ordering::Acquire) {
        Err(SsyncError::Locked)
    } else {
        Ok(())
    }
}
impl Vault {
    pub(super) fn lane(&self) -> Result<MutexGuard<'_, ()>> {
        if self.owner != std::process::id() {
            return Err(SsyncError::Io("inherited vault handle".into()));
        }
        self.lane
            .lock()
            .map_err(|_| SsyncError::Io("writer mutex poisoned".into()))
    }
    /// [`Vault::lane`] for a cancellable caller: a queued call polls and gives
    /// up the moment `cancel` fires, never acquiring the lane afterwards.
    pub(super) fn lane_cancellable(
        &self,
        cancel: &crate::CancelToken,
    ) -> Result<MutexGuard<'_, ()>> {
        if self.owner != std::process::id() {
            return Err(SsyncError::Io("inherited vault handle".into()));
        }
        loop {
            match self.lane.try_lock() {
                Ok(guard) => {
                    cancel.check()?;
                    return Ok(guard);
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    cancel.sleep(std::time::Duration::from_millis(5))?;
                }
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return Err(SsyncError::Io("writer mutex poisoned".into()));
                }
            }
        }
    }
    pub(super) fn work<I, T, R>(
        &self,
        request: &Request,
        prepare: impl FnOnce(&Unlocked<'_>) -> Result<I>,
        run: impl FnOnce(&mut Disk, I, &AtomicBool) -> Result<T>,
        finish: impl FnOnce(&mut Inner, T) -> Result<R>,
    ) -> Result<R> {
        let lane = self.lane()?;
        let g = self.resume(request)?;
        let input = prepare(&g)?;
        self.write_job(
            lane,
            g,
            Job::Mutation,
            move |disk, stop| run(disk, input, stop),
            finish,
        )
    }
    pub(super) fn credit(
        &self,
        mut g: Unlocked<'_>,
        key: Credit,
        time: i64,
        required: bool,
    ) -> Result<()> {
        let lane = match self.lane.try_lock() {
            Ok(lane) if required || wal_bytes(&g.disk)? <= READ_WAL_BUDGET => lane,
            // Leave a large backlog to a non-read job. Used receipts survive
            // lock/process exit; verification is reproducible. Neither path
            // writes another frame to the oversized store WAL.
            Ok(_) | Err(std::sync::TryLockError::WouldBlock) => {
                if let Credit::Used(id) = key {
                    let uses = g.queries.track(g.uses.clone());
                    drop(g);
                    return (Job::Credit { required }).result(uses.record(&id, time));
                }
                g.credits.0.insert(key, time);
                return Ok(());
            }
            Err(_) => return Err(SsyncError::Io("writer mutex poisoned".into())),
        };
        let job = Job::Credit { required };
        self.write_job(
            lane,
            g,
            job,
            move |disk, _| {
                #[cfg(test)]
                crate::tests::credit_write(&disk.index_path);
                job.result(key.apply(&disk.db, &disk.cache_fd, time))
            },
            |_, ()| Ok(()),
        )
    }
    /// SQLite forgets an idle interrupt at the start of the next statement.
    /// Keep a VM at its first row (no tables, no WAL read mark) across the
    /// admission cut: an interrupt after the check then stays effective in
    /// SQLite even if the thread is descheduled before the checkpoint step.
    fn checkpoint(&self, db: &Connection, stop: &AtomicBool) -> Result<()> {
        check(stop)?;
        let timeout: u32 = db.pragma_query_value(None, "busy_timeout", |r| r.get(0))?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        let result = (|| {
            let mut checkpoint = db.prepare("PRAGMA wal_checkpoint(TRUNCATE)")?;
            let mut anchor = db.prepare("SELECT 1")?;
            let mut rows = anchor.query([])?;
            rows.next()?
                .ok_or_else(|| index::corrupt("checkpoint admission"))?;
            let shell = self.process_guard()?;
            check(stop)?; // serialized with Active::cancel, with the interrupt now sticky
            drop(shell);
            #[cfg(test)]
            crate::tests::checkpoint_step();
            checkpoint.query_row([], |r| r.get::<_, i32>(0))?; // BUSY is a row
            Ok(())
        })();
        db.busy_timeout(std::time::Duration::from_millis(timeout.into()))?;
        result
    }
    pub(super) fn maintain_wal(&self, disk: &mut Disk, job: Job, stop: &AtomicBool) -> Result<()> {
        let threshold = if std::mem::take(&mut disk.first_writer_job) {
            1
        } else {
            16 << 20
        };
        if wal_bytes(disk)? >= threshold {
            // An optional read credit can still be written if backfill failed.
            // Keep the sidecar path check and required jobs strict.
            job.result(self.checkpoint(&disk.db, stop))?;
        }
        Ok(())
    }
    pub(super) fn write_job<T, R>(
        &self,
        lane: MutexGuard<'_, ()>,
        mut g: Unlocked<'_>,
        job: Job,
        run: impl FnOnce(&mut Disk, &AtomicBool) -> Result<T>,
        finish: impl FnOnce(&mut Inner, T) -> Result<R>,
    ) -> Result<R> {
        let mutation = matches!(job, Job::Mutation);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        g.disk
            .db
            .progress_handler(2048, Some(move || flag.load(Ordering::Acquire)))?;
        let ro = g
            .standby
            .take()
            .ok_or_else(|| index::corrupt("missing reader connection"))?;
        let fence = Arc::new(WriterFence {
            owner: std::thread::current().id(),
            closed: Default::default(),
        });
        let _closing = fence.closed.write().expect("new close fence");
        let mut writer = std::mem::replace(&mut g.disk, ro);
        g.active = Some(Active {
            fence: fence.clone(),
            stop: stop.clone(),
            interrupt: writer.db.get_interrupt_handle(),
        });
        let before = if mutation {
            std::mem::take(&mut g.credits)
        } else {
            Effects::default()
        };
        let before_use = writer.clock.load(Ordering::Relaxed);
        drop(g);
        // Keep both synchronization guards on the *outside* of the unwind
        // boundary. The detached connection is dropped on the inside.
        let completed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let result = (|| {
                self.maintain_wal(&mut writer, job, &stop)?;
                check(&stop)?;
                if mutation {
                    writer
                        .uses
                        .clone()
                        .drain(self, &mut writer, &stop, before_use, false)?;
                }
                before.apply(self, &mut writer, &stop)?;
                run(&mut writer, &stop)
            })();
            // The SQL commit already published both data and revisions. Drain only
            // the credits pending now, never wait for arriving hits to go quiet.
            let mut shell = self.process_guard()?;
            let s = shell.session.as_mut().ok_or(SsyncError::Locked)?;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                result.and_then(|value| finish(s, value))
            }));
            let result = match result {
                Ok(result) => result,
                Err(panic) => {
                    drop(shell);
                    std::panic::resume_unwind(panic)
                }
            };
            let batch = if mutation {
                std::mem::take(&mut s.credits)
            } else {
                // An opportunistic hit never pays for an entire backlog.
                Effects(s.credits.0.pop_first().into_iter().collect())
            };
            let through = writer.clock.load(Ordering::Relaxed);
            drop(shell);
            let credits = batch.apply(self, &mut writer, &stop).and_then(|()| {
                writer
                    .uses
                    .clone()
                    .drain(self, &mut writer, &stop, through, !mutation)
            });
            let hook = writer.db.progress_handler(0, None::<fn() -> bool>);
            let mut shell = self.process_guard()?;
            let s = shell.session.as_mut().ok_or(SsyncError::Locked)?;
            s.active = None;
            s.standby = Some(std::mem::replace(&mut s.disk, writer));
            hook?;
            job.result(credits)?;
            result
        }));
        match completed {
            Ok(result) => result,
            Err(panic) => {
                // A concurrent lock may already have retired this session.
                // Never hand its standby back as a writer. Preserve both
                // joins for other closers and for the next opener.
                let mut shell = self.inner.lock().expect("detached job outside shell");
                if shell.session.is_some() {
                    self.retire_session(&mut shell);
                }
                drop(shell);
                drop(_closing);
                drop(lane);
                std::panic::resume_unwind(panic)
            }
        }
    }
    pub(super) fn recover(&self, id: Arc<()>) -> Result<()> {
        let request = self.unlocked()?.request()?;
        if !Arc::ptr_eq(&request.session, &id) {
            return Err(SsyncError::Locked);
        }
        let result = self.work(
            &request,
            |_| Ok(()),
            |disk, (), stop| disk.reconcile_on_unlock(&self.blob_reads, stop),
            |_, _| Ok(()),
        );
        if result.is_err() {
            #[cfg(test)]
            crate::tests::recovery_failed();
            let g = self.process_guard()?;
            if g.session
                .as_ref()
                .is_some_and(|s| Arc::ptr_eq(&id, &s.session_id))
            {
                self.close_session(g)?;
            }
        }
        result
    }
}
