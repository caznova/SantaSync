//! Independent, non-queueing read transactions. A permit covers opening the
//! connection, SQL, rollback and destruction (including errors).
use super::*;
use std::{
    collections::HashMap,
    sync::{
        Condvar,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Default)]
pub(super) struct Pool {
    state: Mutex<State>,
    drained: Condvar,
    stop: Arc<AtomicBool>,
}
#[derive(Default)]
struct State {
    staging: Option<u64>,
    local: usize,
    next: u64,
    busy: HashMap<u64, Option<rusqlite::InterruptHandle>>,
    idle: Vec<Connection>,
}
/// Sole writer has a page transaction open. An idle read mark is reusable
/// only until this guard is dropped, *before* that transaction can commit.
#[must_use]
pub(super) struct Staging<'a>(&'a Pool);
impl Drop for Staging<'_> {
    fn drop(&mut self) {
        let mut s = self.0.state();
        s.staging = None;
        s.idle
            .retain(|db| db.is_autocommit() || db.execute_batch("ROLLBACK").is_ok());
    }
}
impl Pool {
    pub fn staging(&self) -> Staging<'_> {
        let mut s = self.state();
        s.staging = Some(s.next);
        s.next += 1;
        Staging(self)
    }
    #[cfg(test)]
    pub fn instrument(&self, hook: impl FnOnce(&mut Connection)) {
        hook(
            self.state()
                .idle
                .last_mut()
                .expect("prepared read connection"),
        );
    }
    pub fn with_reader(db: Connection) -> Result<Arc<Self>> {
        let pool = Arc::new(Self::default());
        pool.state().idle.push(pool.interruptible(db)?);
        Ok(pool)
    }
    fn interruptible(&self, mut db: Connection) -> Result<Connection> {
        let stop = self.stop.clone();
        db.progress_handler(1024, Some(move || stop.load(Ordering::Acquire)))?;
        Ok(db)
    }
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    // Called under the shell lock. No new query can register after this.
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Release);
        let mut s = self.state();
        for interrupt in s.busy.values().flatten() {
            interrupt.interrupt();
        }
        s.idle.clear();
    }
    pub fn wait(&self) {
        drop(
            self.drained
                .wait_while(self.state(), |s| s.local != 0 || !s.busy.is_empty())
                .unwrap_or_else(|e| e.into_inner()),
        );
    }
    pub fn has_busy(&self) -> bool {
        let s = self.state();
        s.local != 0 || !s.busy.is_empty()
    }
    pub fn drain_idle_for_vacuum(&self) {
        let mut s = self.state();
        for db in s.idle.drain(..) {
            if !db.is_autocommit() {
                let _ = db.execute_batch("ROLLBACK");
            }
            drop(db);
        }
    }
}
/// A key used outside the shell, only for bounded local work. The value is
/// dropped before waking closers; this lease never spans a network call.
pub(super) struct Live<T> {
    value: Option<T>,
    pool: Arc<Pool>,
}
impl<T> std::ops::Deref for Live<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.value.as_ref().expect("live value")
    }
}
impl<T> Drop for Live<T> {
    fn drop(&mut self) {
        drop(self.value.take());
        self.pool.state().local -= 1;
        self.pool.drained.notify_all();
    }
}
impl Pool {
    pub fn track<T>(self: &Arc<Self>, value: T) -> Live<T> {
        self.state().local += 1;
        Live {
            value: Some(value),
            pool: self.clone(),
        }
    }
}
struct Lease {
    pool: Arc<Pool>,
    id: u64,
    staging: Option<u64>,
    db: Option<Connection>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(db) = self.db.take() {
            let mut s = self.pool.state();
            let same_page = self.staging.is_some() && self.staging == s.staging;
            let clean = same_page || db.is_autocommit() || db.execute_batch("ROLLBACK").is_ok();
            if clean && !self.pool.stop.load(Ordering::Acquire) && s.idle.len() < 4 {
                s.idle.push(db);
            }
        }
        self.pool.state().busy.remove(&self.id);
        self.pool.drained.notify_all();
    }
}
impl Vault {
    pub(super) fn query<T>(
        &self,
        f: impl FnOnce(&Connection, &AtomicBool) -> Result<T>,
    ) -> Result<T> {
        self.query_with_limit(self.unlocked()?, 50, f)
    }
    pub(super) fn query_for<T>(
        &self,
        request: &Request,
        f: impl FnOnce(&Connection, &AtomicBool) -> Result<T>,
    ) -> Result<T> {
        self.query_with_limit(self.resume(request)?, 50, f)
    }
    pub(super) fn point_query<T>(
        &self,
        f: impl FnOnce(&Connection, &AtomicBool) -> Result<T>,
    ) -> Result<T> {
        // Scans cannot consume the last two permits used by get_node and reads.
        self.query_with_limit(self.unlocked()?, 52, f)
    }
    fn query_with_limit<T>(
        &self,
        g: Unlocked<'_>,
        limit: usize,
        f: impl FnOnce(&Connection, &AtomicBool) -> Result<T>,
    ) -> Result<T> {
        let pool = g.queries.clone();
        let mut s = pool.state();
        if s.busy.len() >= limit {
            return Err(SsyncError::Io("too many concurrent index reads".into()));
        }
        let id = s.next;
        s.next += 1;
        let staging = s.staging;
        let idle = s.idle.pop();
        s.busy
            .insert(id, idle.as_ref().map(Connection::get_interrupt_handle));
        drop(s);
        let mut lease = Lease {
            pool: pool.clone(),
            id,
            staging,
            db: idle,
        };
        if lease.db.is_none() {
            // The permit is already counted and fenced before secret/DB open.
            let key = g.master()?.local_key();
            let path = g.index_path.clone();
            drop(g);
            let db = keyed_connection(
                &path,
                &key,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ConnectionUse::Session,
            )?
            .ok_or_else(|| index::corrupt("query database authentication"))?;
            let db = pool.interruptible(db)?;
            let mut s = pool.state();
            work::check(&pool.stop)?;
            s.busy.insert(id, Some(db.get_interrupt_handle()));
            lease.db = Some(db);
        } else {
            drop(g);
        }
        let db = lease.db.as_ref().expect("registered connection");
        let begin = if db.is_autocommit() {
            db.execute_batch("BEGIN")
        } else {
            Ok(())
        };
        let result = begin
            .map_err(Into::into)
            .and_then(|()| f(db, &lease.pool.stop));
        if result.is_err() {
            lease.staging = None;
        }
        work::check(&lease.pool.stop)?;
        result
    }
}
