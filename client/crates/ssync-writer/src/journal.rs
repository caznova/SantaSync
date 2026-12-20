//! One SQLite owner coalesces currently queued file-worker requests into FULL-sync transactions.
//! A worker gets its result *after* commit. No SQL lock/transaction spans source or network I/O.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

#[derive(Default)]
pub(crate) struct Authenticated {
    pub records: crate::replay::Records,
    pub repair: bool,
    pub has_damaged_files: bool,
    // Watch for interrupted requests, including ones still in flight at the last replay.
    pub pending: HashMap<Id, Option<(u64, Hash)>>,
    pub recovered: HashMap<i64, Stamp>,
}

#[derive(Clone, Copy)]
pub(crate) struct Skip {
    pub src: i64,
    pub generation: i64,
}

pub(crate) enum Decision {
    Unchanged(Skip),
    Unreadable(u64),
    TooLarge,
    Upload(Stage),
}

use rusqlite::{Connection, OptionalExtension, params};
use ssync_format::{FileKey, Hash, Id, blob};

use crate::state::{Destination, Stamp};
use crate::{Error, Result, source::Change};

type Ack = Box<dyn FnOnce() + Send>;
type Request = Box<dyn FnOnce(&Connection) -> Result<Ack> + Send>;

pub(crate) struct Journal {
    send: mpsc::Sender<Request>,
    prefix_failed: AtomicBool,
    authenticated: Arc<Authenticated>,
    vault: Id,
}

impl Journal {
    pub fn run<T>(
        db: &mut Connection,
        vault: Id,
        workers: usize,
        authenticated: Arc<Authenticated>,
        work: impl FnOnce(&Journal) -> T,
    ) -> Result<T> {
        let (send, recv) = mpsc::channel::<Request>();
        std::thread::scope(|scope| {
            let owner = scope.spawn(move || -> Result<()> {
                while let Ok(first) = recv.recv() {
                    let tx = db.transaction()?;
                    let mut replies = Vec::new();
                    // A short group-commit deadline lets neighboring workers share the disk
                    // flush without ever depending on a slow file or a held buffer permit.
                    let until = std::time::Instant::now() + std::time::Duration::from_millis(4);
                    replies.push(first(&tx)?);
                    while replies.len() < workers {
                        let Ok(req) = recv.recv_timeout(
                            until.saturating_duration_since(std::time::Instant::now()),
                        ) else {
                            break;
                        };
                        replies.push(req(&tx)?);
                    }
                    tx.commit()?;
                    for reply in replies {
                        reply();
                    }
                }
                Ok(())
            });
            // Dropping the last sender stops the owner, including on unwind. Conversely a DB
            // failure drops all pending reply channels, waking every worker without a false ack.
            let result = work(&Journal {
                send,
                prefix_failed: AtomicBool::new(false),
                vault,
                authenticated,
            });
            owner
                .join()
                .map_err(|_| Error::State("journal worker panicked".into()))??;
            Ok(result)
        })
    }

    fn call<T: Send + 'static>(
        &self,
        query: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (send, recv) = mpsc::channel();
        let stopped = || Error::State("file journal stopped".into());
        self.send
            .send(Box::new(move |db| {
                let result = query(db)?;
                Ok(Box::new(move || {
                    let _ = send.send(result);
                }))
            }))
            .map_err(|_| stopped())?;
        recv.recv().map_err(|_| stopped())
    }

    pub fn begin(
        &self,
        parent: Destination,
        path: PathBuf,
        stamp: Stamp,
        framed: bool,
    ) -> Result<Decision> {
        let vault = self.vault;
        let authenticated = self.authenticated.clone();
        self.call(move |db| Self::stage(db, vault, parent, &path, stamp, &authenticated, framed))
    }

    pub(super) fn stage(
        db: &Connection,
        vault: Id,
        destination: Destination,
        path: &std::path::Path,
        stamp: Stamp,
        authenticated: &Authenticated,
        framed: bool,
    ) -> Result<Decision> {
        // Only a negative diagnosis follows an explicitly repaired parent. It can block
        // a path or require new work; it can never produce an Unchanged decision.
        let parent = destination.node;
        let bytes = path.as_os_str().as_encoded_bytes();
        // Look up first: an unchanged rerun should need no write transaction or fsync.
        let src = match db
            .prepare_cached("SELECT id FROM sources WHERE vault=? AND path=?")?
            .query_row(params![vault, bytes], |r| r.get::<_, i64>(0))
            .optional()?
        {
            Some(id) => id,
            None => {
                db.prepare_cached("INSERT INTO sources(vault,path,size,ns) VALUES(?,?,?,?)")?
                    .execute(params![
                        vault,
                        bytes,
                        stamp.sql_size()?,
                        stamp.ns.to_string()
                    ])?;
                return Self::fresh(db, db.last_insert_rowid(), parent, stamp, framed);
            }
        };
        crate::state::observe_file(db, vault, bytes, stamp)?;
        if authenticated
            .recovered
            .get(&src)
            .is_some_and(|s| *s != stamp)
        {
            crate::state::record_change(db, vault, Change::Leaf(path.into()))?;
        }
        if let Some(decision) = Self::existing(db, src, destination, stamp, authenticated)? {
            if matches!(decision, Decision::Unchanged(_)) {
                db.prepare_cached("DELETE FROM staging WHERE src=?")?
                    .execute([src])?;
            }
            return Ok(decision);
        }
        db.prepare_cached("DELETE FROM staging WHERE src=?")?
            .execute([src])?;
        Self::fresh(db, src, parent, stamp, framed)
    }

    pub(super) fn existing(
        db: &Connection,
        src: i64,
        destination: Destination,
        stamp: Stamp,
        authenticated: &Authenticated,
    ) -> Result<Option<Decision>> {
        let parent = destination.node;
        let damaged = if authenticated.has_damaged_files {
            db.prepare_cached(
                "SELECT seq FROM damaged_files WHERE src=? AND route=? ORDER BY seq DESC LIMIT 1",
            )?
            .query_row(params![src, destination.route], |r| {
                Ok(u64::from_be_bytes(r.get(0)?))
            })
            .optional()?
        } else {
            None
        };
        if let Some(seq) = damaged
            && !authenticated.repair
        {
            return Ok(Some(Decision::Unreadable(seq)));
        }
        let args = params![src, parent, stamp.sql_size()?, stamp.ns.to_string()];
        if let Some((seq, record, current, generation)) = db
            .prepare_cached("SELECT i.seq,i.record,i.generation=s.generation,i.generation FROM imported i JOIN sources s ON s.id=i.src WHERE i.src=? AND i.parent=? AND i.size=? AND i.ns=?")?
            .query_row(args, |r| {
                Ok((u64::from_be_bytes(r.get(0)?), r.get::<_, Id>(1)?,r.get::<_,bool>(2)?,r.get(3)?))
            })
            .optional()?
        {
            if authenticated.records.get(seq)? == Some(record) {
                if current && damaged.is_none() {
                    return Ok(Some(Decision::Unchanged(Skip { src, generation })));
                }
            } else if !authenticated.repair {
                return Ok(Some(Decision::Unreadable(seq)));
            }
        }
        let staged = db
            .prepare_cached(
                "SELECT t.fk,e.version,e.chunk_size FROM staging t JOIN sources s ON t.src=s.id
                 LEFT JOIN stage_encoding e ON t.src=e.src AND t.fk=e.fk
                 WHERE t.src=? AND t.parent=? AND t.content_generation=s.content_generation
                   AND t.size=? AND t.ns=? AND t.identity=?",
            )?
            .query_row(
                params![
                    src,
                    parent,
                    stamp.sql_size()?,
                    stamp.ns.to_string(),
                    stamp.identity()
                ],
                |r| {
                    let bytes = r
                        .get_ref(0)?
                        .as_blob()?
                        .try_into()
                        .map_err(|_| rusqlite::Error::InvalidQuery)?;
                    // Pre-v2 stages do not have an encoding row.
                    Ok(Stage {
                        src,
                        key: FileKey::from_bytes(bytes),
                        resumed: true,
                        version: r.get::<_, Option<u32>>(1)?.unwrap_or(0),
                        chunk_size: r
                            .get::<_, Option<u32>>(2)?
                            .unwrap_or(blob::WRITER_CHUNK_SIZE),
                    })
                },
            )
            .optional()?;
        Ok(staged.map(Decision::Upload))
    }

    pub(super) fn resume_chunks(
        db: &Connection,
        vault: Id,
        destination: Destination,
        path: &std::path::Path,
        stamp: Stamp,
        authenticated: &Authenticated,
    ) -> Result<Vec<Hash>> {
        let src = db.prepare_cached(
            "SELECT t.src FROM sources s JOIN staging t ON t.src=s.id
             WHERE s.vault=? AND s.path=? AND t.parent=? AND t.content_generation=s.content_generation",
        )?.query_row(params![vault, path.as_os_str().as_encoded_bytes(), destination.node], |r| r.get(0)).optional()?;
        let Some(src) = src else {
            return Ok(Vec::new());
        };
        if authenticated
            .recovered
            .get(&src)
            .is_some_and(|s| *s != stamp)
        {
            return Ok(Vec::new());
        }
        if !matches!(
            Self::existing(db, src, destination, stamp, authenticated)?,
            Some(Decision::Upload(_))
        ) {
            return Ok(Vec::new());
        }
        let mut query = db.prepare_cached("SELECT blob FROM chunks WHERE src=? AND idx>=0")?;
        Ok(query
            .query_map([src], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn fresh(
        db: &Connection,
        src: i64,
        parent: Id,
        stamp: Stamp,
        framed: bool,
    ) -> Result<Decision> {
        let chunk_size = match blob::adaptive_chunk_size(stamp.size, framed) {
            Ok(size) => size,
            Err(ssync_format::Error::FileTooLarge) => return Ok(Decision::TooLarge),
            Err(e) => return Err(e.into()),
        };
        let key = FileKey::generate()?;
        db.prepare_cached("INSERT INTO staging SELECT ?1,?2,?3,?4,?5,?6,content_generation FROM sources WHERE id=?1")?
            .execute(params![
                src,
                stamp.sql_size()?,
                stamp.ns.to_string(),
                stamp.identity(),
                key.as_bytes(),parent
            ])?;
        let version: u32 = if stamp.size >= ssync_format::delta::MIN_DELTA_FILE_SIZE {
            3
        } else {
            2
        };
        // Both callers already own a transaction: a new key and its encoding commit together.
        db.prepare_cached("INSERT INTO stage_encoding VALUES(?,?,?,?)")?
            .execute(params![src, key.as_bytes(), version, chunk_size])?;
        Ok(Decision::Upload(Stage {
            src,
            key,
            resumed: false,
            version,
            chunk_size,
        }))
    }

    pub fn record_change(&self, change: Change) -> Result<()> {
        let vault = self.vault;
        let prefix = matches!(change, Change::Tree(_));
        self.call(move |db| crate::state::record_change(db, vault, change))?;
        if prefix {
            self.prefix_failed.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub fn prefix_failed(&self) -> bool {
        self.prefix_failed.load(Ordering::Acquire)
    }

    pub fn thumbnail(
        &self,
        src: i64,
        hash: Hash,
        attempt: bool,
    ) -> Result<(bool, Option<ssync_format::record::Thumb>)> {
        self.call(move |db| {
            let required=db.prepare_cached("SELECT 1 FROM made_thumbs WHERE hash=?")?.exists([hash])?;
            let staged=db.prepare_cached("SELECT blob,width,height FROM chunks JOIN staged_thumbs USING(src) WHERE src=? AND idx=-1")?.query_row([src],|r| Ok(ssync_format::record::Thumb {blob_id:r.get(0)?,width:r.get(1)?,height:r.get(2)?})).optional()?;
            if attempt && !required {
                db.prepare_cached("INSERT INTO preview_attempts VALUES(?,?)")?.execute(params![src,hash])?;
            }
            Ok((required,staged))
        })
    }
    pub fn no_preview(&self, src: i64) -> Result<()> {
        self.call(move |db| {
            db.prepare_cached("DELETE FROM preview_attempts WHERE src=?")?
                .execute([src])?;
            Ok(())
        })
    }

    pub fn remember_thumbnail(
        &self,
        src: i64,
        hash: Hash,
        digest: Hash,
        id: Hash,
        width: u32,
        height: u32,
    ) -> Result<()> {
        self.call(move |db| {
            db.prepare_cached("DELETE FROM preview_attempts WHERE src=?")?
                .execute([src])?;
            db.prepare_cached("INSERT OR IGNORE INTO made_thumbs VALUES(?)")?
                .execute([hash])?;
            db.prepare_cached("INSERT OR REPLACE INTO staged_thumbs VALUES(?,?,?)")?
                .execute(params![src, width, height])?;
            db.prepare_cached("INSERT OR REPLACE INTO chunks VALUES(?,-1,?,?)")?
                .execute(params![src, digest, id])?;
            Ok(())
        })
    }

    pub fn chunk(&self, src: i64, idx: i64) -> Result<Option<(Hash, Hash)>> {
        self.call(move |db| {
            Ok(db
                .prepare_cached("SELECT digest,blob FROM chunks WHERE src=? AND idx=?")?
                .query_row(params![src, idx], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?)
        })
    }

    pub fn remember(&self, src: i64, chunks: Vec<(i64, Hash, Hash)>) -> Result<()> {
        self.call(move |db| {
            let mut stmt = db.prepare_cached("INSERT OR REPLACE INTO chunks VALUES(?,?,?,?)")?;
            for (idx, digest, id) in chunks {
                stmt.execute(params![src, idx, digest, id])?;
            }
            Ok(())
        })
    }
}

pub(crate) struct Stage {
    pub src: i64,
    pub key: FileKey,
    pub resumed: bool,
    pub version: u32,
    pub chunk_size: u32,
}
