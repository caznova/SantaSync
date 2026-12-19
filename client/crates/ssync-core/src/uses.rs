//! A contended hit cannot join the index writer's transaction: that writer
//! may roll back, and the read must not wait for it. Stage just the latest
//! stamp per blob in an independent, encrypted write-in-progress. Acknowledge
//! a receipt only after store.db commits; replay is idempotent.
use super::*;
use ssync_format::Hash;
use std::sync::atomic::AtomicBool;

pub(super) const PREFIX: &str = ".ssync-uses-";
/// SQLCipher's public 16-byte salt identifies this encrypted store even after
/// a move. A replacement with the same K_local (or inode) has its own salt.
pub(super) fn name(store: &Path) -> Result<Option<String>> {
    if !leaf(store)?.is_some_and(|m| m.is_file() && m.len() >= 16) {
        return Ok(None);
    }
    #[cfg(windows)]
    let mut file = ssync_win32::open_file_nofollow_ro(store)?;
    #[cfg(unix)]
    use rustix::fs::{Mode, OFlags, open};
    #[cfg(unix)]
    let mut file = File::from(open(
        store,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?);
    let mut salt = [0; 16];
    file.read_exact(&mut salt)?;
    Ok(Some(format!("{PREFIX}{}", hex::encode(salt))))
}

pub(super) struct Journal {
    path: PathBuf,
    key: LocalKey,
    db: Mutex<Option<Connection>>,
}
impl Journal {
    pub fn open(store: &Path, key: LocalKey) -> Result<(Arc<Self>, i64)> {
        let path =
            store.with_file_name(name(store)?.ok_or_else(|| index::corrupt("missing store salt"))?);
        let mut highest = 0;
        let db = if leaf(&path)?.is_some() {
            let db = Self::connection(&path, &key)?;
            highest = db.query_row("SELECT coalesce(max(used),0) FROM pending", [], |r| {
                r.get(0)
            })?;
            if highest == 0 {
                // Last acknowledgement committed, but the process may have
                // stopped before removing the now-empty handoff.
                drop(db);
                remove_file(&path)?;
                None
            } else {
                Some(db)
            }
        } else {
            None
        };
        Ok((
            Arc::new(Self {
                path,
                key,
                db: Mutex::new(db),
            }),
            highest,
        ))
    }
    fn connection(path: &Path, key: &LocalKey) -> Result<Connection> {
        let db = open_encrypted(path, key, OpenFlags::SQLITE_OPEN_READ_WRITE)?
            .ok_or_else(|| index::corrupt("pending use authentication"))?;
        db.execute_batch("PRAGMA synchronous=FULL")?;
        Ok(db)
    }
    fn create(&self) -> Result<Connection> {
        let dir = self.path.parent().expect("store directory");
        let part = tempfile::Builder::new()
            .prefix(".ssync-staging-")
            .tempfile_in(dir)?;
        let db = Self::connection(part.path(), &self.key)?;
        db.execute_batch("CREATE TABLE pending(blob BLOB PRIMARY KEY, first INTEGER NOT NULL UNIQUE, used INTEGER NOT NULL UNIQUE) WITHOUT ROWID")?;
        db.close().map_err(|(_, e)| e)?;
        part.as_file().sync_all()?;
        part.persist_noclobber(&self.path).map_err(|e| e.error)?;
        sync_dir(dir)?;
        Self::connection(&self.path, &self.key)
    }
    pub fn record(&self, blob: &Hash, used: i64) -> Result<()> {
        let mut slot = self.db.lock().expect("use journal");
        if slot.is_none() {
            *slot = Some(if leaf(&self.path)?.is_some() {
                Self::connection(&self.path, &self.key)?
            } else {
                self.create()?
            });
        }
        slot.as_ref().expect("initialized journal").prepare_cached(
            "INSERT INTO pending VALUES(?1,?2,?2) ON CONFLICT(blob) DO UPDATE SET used=max(used,?2)",
        )?.execute(params![blob, used])?;
        Ok(())
    }
    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.db.lock().unwrap().as_ref().map_or(0, |db| {
            db.query_row("SELECT count(*) FROM pending", [], |r| r.get(0))
                .unwrap()
        })
    }
    pub fn drain(
        &self,
        vault: &Vault,
        writer: &mut Disk,
        stop: &AtomicBool,
        through: i64,
        one: bool,
    ) -> Result<()> {
        // Eligibility is the first outstanding receipt, not the latest hit.
        // A later hit can neither hide an eligible blob nor keep us draining
        // it forever: first stays fixed until ack, and the cursor passes it.
        let mut after = 0;
        loop {
            work::check(stop)?;
            let batch = {
                let slot = self.db.lock().expect("use journal");
                let Some(journal) = slot.as_ref() else {
                    return Ok(());
                };
                journal
                    .prepare_cached(
                        "SELECT blob,used,first FROM pending WHERE first>? AND first<=? ORDER BY first LIMIT ?",
                    )?
                    .query_map(params![after, through, if one { 1 } else { 128 }], |r| {
                        Ok((r.get::<_, Hash>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            if batch.is_empty() {
                return Ok(());
            }
            let tx = writer.db.transaction()?;
            for (id, time, first) in &batch {
                after = *first;
                work::check(stop)?;
                blobs::record_use(&tx, &writer.cache_fd, id, *time)?;
            }
            tx.commit()?;
            let mut slot = self.db.lock().expect("use journal");
            let journal = slot.as_mut().expect("sole drain on writer lane");
            let tx = journal.transaction()?;
            for (id, time, _) in &batch {
                tx.prepare_cached("DELETE FROM pending WHERE blob=? AND used=?")?
                    .execute(params![id, time])?;
            }
            tx.commit()?;
            if !journal.query_row("SELECT EXISTS(SELECT 1 FROM pending)", [], |r| {
                r.get::<_, bool>(0)
            })? {
                drop(slot.take());
                remove_file(&self.path)?;
                return Ok(());
            }
            if one {
                return Ok(());
            }
            drop(slot);
            vault.maintain_wal(writer, work::Job::Mutation, stop)?;
        }
    }
}
