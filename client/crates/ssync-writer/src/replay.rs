//! Import's projection of the reducer. An existing file's digest is needed only to decide
//! conflicts during replay. Keys, chunk IDs, thumbnails and media never enter this store.
//! Per-file rows live in an encrypted scratch database under the locked state directory, so
//! replay keeps no per-file id or summary in RAM (ponytail: the scratch is rebuilt from the
//! whole log every run; persist it and resume from `answer_head` or a trusted checkpoint once
//! the writer learns checkpoint bootstrap).
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use ssync_format::{Id, LocalKey, Node, NodeKind, NodeStore, record::FileInfo};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::Result;

const SCHEMA: &str = "CREATE TABLE nodes(id BLOB PRIMARY KEY NOT NULL, parent BLOB NOT NULL, name TEXT NOT NULL, created BLOB NOT NULL, seq BLOB NOT NULL, removed INTEGER NOT NULL, hash BLOB); CREATE TABLE minted(id BLOB PRIMARY KEY NOT NULL); CREATE TABLE records(seq BLOB PRIMARY KEY NOT NULL, id BLOB NOT NULL UNIQUE)";

pub(super) struct ReplayStore {
    db: Arc<Mutex<Connection>>,
    // None for the in-memory test store; the scratch file is unlinked on drop.
    path: Option<(PathBuf, u64, u64)>,
    pending: u32,
}
impl ReplayStore {
    /// A throwaway SQLCipher scratch under `dir`, keyed like writer.db. A stale file from an
    /// interrupted run is never authoritative; the log rebuilds every row.
    pub fn open(dir: &Path, key: &LocalKey) -> Result<Self> {
        // Crash only loses rows the next open rebuilds from the log; skip scratch fsyncs.
        let init = format!("PRAGMA journal_mode=MEMORY; PRAGMA synchronous=OFF; {SCHEMA}");
        let (db, path) = crate::state::open_scratch(dir, crate::state::REPLAY_NAME, key, &init)?;
        Ok(Self {
            db: Arc::new(Mutex::new(db)),
            path: Some(path),
            pending: 0,
        })
    }

    #[cfg(test)]
    pub fn memory() -> Result<Self> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(SCHEMA)?;
        Ok(Self {
            db: Arc::new(Mutex::new(db)),
            path: None,
            pending: 0,
        })
    }

    /// Mint-uniqueness over every replayed id plus ids claimed earlier this run.
    pub fn claim(&mut self, id: Id) -> Result<bool> {
        let db = self.db.lock().expect("replay store");
        if db
            .prepare_cached("SELECT 1 FROM nodes WHERE id=?")?
            .exists(params![id])?
        {
            return Ok(false);
        }
        crate::state::scratch_write(&db, &mut self.pending)?;
        Ok(db
            .prepare_cached("INSERT INTO minted(id) VALUES(?1) ON CONFLICT DO NOTHING")?
            .execute(params![id])?
            == 1)
    }

    /// Records the authenticated (seq, id) pair; `false` rejects a repeated record id.
    pub fn record(&mut self, seq: u64, id: Id) -> Result<bool> {
        let db = self.db.lock().expect("replay store");
        crate::state::scratch_write(&db, &mut self.pending)?;
        Ok(db
            .prepare_cached("INSERT INTO records(seq,id) VALUES(?1,?2) ON CONFLICT DO NOTHING")?
            .execute(params![seq.to_be_bytes(), id])?
            == 1)
    }

    /// Shared lookup handle for the journal thread; `Records::default()` sees no rows.
    pub fn records(&self) -> Records {
        Records(Some(self.db.clone()))
    }

    pub fn names(&self, dest: &[String]) -> Result<Names> {
        let mut out = Names::default();
        let requested: HashSet<_> = dest.iter().map(String::as_str).collect();
        // A requested display component can come from its literal stored name or
        // from that name without the final synthetic suffix. No other file matters.
        let mut bases = requested.clone();
        for &name in &requested {
            if let Some((base, suffix)) = name.rsplit_once(" (")
                && suffix
                    .strip_suffix(')')
                    .is_some_and(|n| n.parse::<usize>().is_ok())
            {
                bases.insert(base);
            }
        }
        // Stream the sibling groups in the reducer's order (parent, name, created, id).
        // Files matter for --to display ranks and ambiguity, but not for mirroring local
        // source folders by stored name.
        let mut sql =
            String::from("SELECT parent,name,id,hash FROM nodes WHERE removed=0 AND (hash IS NULL");
        if !bases.is_empty() {
            sql.push_str(" OR name IN (");
            sql.push_str(&"?,".repeat(bases.len()));
            sql.pop();
            sql.push(')');
        }
        sql.push_str(") ORDER BY parent,name,created,id");
        let db = self.db.lock().expect("replay store");
        let mut stmt = db.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(bases.iter().copied()))?;
        let mut group: Option<(Id, String)> = None;
        let mut rank = 0usize;
        while let Some(row) = rows.next()? {
            let id: Vec<u8> = row.get(2)?;
            let id: Id = id.try_into().map_err(|_| rusqlite::Error::InvalidQuery)?;
            let parent: Vec<u8> = row.get(0)?;
            let parent: Id = parent
                .try_into()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let name: String = row.get(1)?;
            let dir = row.get::<_, Option<Vec<u8>>>(3)?.is_none();
            match &group {
                Some((p, n)) if *p == parent && *n == name => rank += 1,
                _ => {
                    group = Some((parent, name.clone()));
                    rank = 0;
                }
            }
            if dir {
                match out.folders.entry((parent, name.clone())) {
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(id);
                    }
                    std::collections::hash_map::Entry::Occupied(e) => {
                        out.namesakes.entry(e.key().clone()).or_default().push(id);
                    }
                }
            }
            if !requested.is_empty() {
                let display = ssync_format::name::display_name(&name, rank);
                if requested.contains(display.as_str()) {
                    out.requested
                        .entry((parent, display))
                        .and_modify(|t| *t = Target::Ambiguous)
                        .or_insert(if dir {
                            Target::Directory(id, name.clone())
                        } else {
                            Target::File
                        });
                }
            }
        }
        Ok(out)
    }
}
impl NodeStore for ReplayStore {
    type Error = rusqlite::Error;
    fn get(&self, id: &Id) -> std::result::Result<Option<Node>, rusqlite::Error> {
        let db = self.db.lock().expect("replay store");
        Ok(db
            .prepare_cached("SELECT parent,name,created,seq,removed,hash FROM nodes WHERE id=?")?
            .query_row(params![id], |r| {
                let parent: Vec<u8> = r.get(0)?;
                let created: Vec<u8> = r.get(2)?;
                let seq: Vec<u8> = r.get(3)?;
                let hash: Option<Vec<u8>> = r.get(5)?;
                Ok(Node {
                    id: *id,
                    parent_id: parent
                        .try_into()
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    name: r.get(1)?,
                    created_seq: u64::from_be_bytes(
                        created
                            .try_into()
                            .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    ),
                    seq: u64::from_be_bytes(
                        seq.try_into().map_err(|_| rusqlite::Error::InvalidQuery)?,
                    ),
                    removed: r.get(4)?,
                    mtime_ms: 0,
                    kind: if hash.is_some() {
                        NodeKind::File
                    } else {
                        NodeKind::Dir
                    },
                    file: hash.map(|h| {
                        let mut file = FileInfo::default();
                        file.content_hash.extend_from_slice(&h);
                        file
                    }),
                })
            })
            .optional()?)
    }
    fn put(&mut self, node: Node) -> std::result::Result<(), rusqlite::Error> {
        let hash: Option<[u8; 32]> = node.file.map(|f| {
            f.content_hash
                .as_slice()
                .try_into()
                .expect("validated file digest")
        });
        let db = self.db.lock().expect("replay store");
        crate::state::scratch_write(&db, &mut self.pending)?;
        db.prepare_cached(
            "INSERT OR REPLACE INTO nodes(id,parent,name,created,seq,removed,hash) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        )?
        .execute(params![
                node.id,
                node.parent_id,
                node.name,
                node.created_seq.to_be_bytes(),
                node.seq.to_be_bytes(),
                node.removed,
                hash,
            ],
        )?;
        Ok(())
    }
}
impl Drop for ReplayStore {
    fn drop(&mut self) {
        // Unlink while the fd is still open (journal_mode=MEMORY: no sidecars); the
        // connection closes once this and every cloned `Records` handle have dropped.
        if let Some(path) = &self.path {
            crate::state::unlink_scratch(path);
        }
    }
}

/// Shared handle for the scratch's `records(seq,id)` index; `Default` sees no rows.
#[derive(Clone, Default)]
pub(super) struct Records(Option<Arc<Mutex<Connection>>>);
impl Records {
    pub fn get(&self, seq: u64) -> Result<Option<Id>> {
        let Some(db) = &self.0 else {
            return Ok(None);
        };
        Ok(db
            .lock()
            .expect("replay store")
            .prepare_cached("SELECT id FROM records WHERE seq=?")?
            .query_row(params![seq.to_be_bytes()], |r| r.get::<_, Id>(0))
            .optional()?)
    }
}

pub(super) type Folders = HashMap<(Id, String), Id>;
#[derive(Debug, PartialEq)]
pub(super) enum Target {
    Directory(Id, String),
    File,
    Ambiguous,
}
#[derive(Default)]
pub(super) struct Names {
    pub folders: Folders,
    pub namesakes: HashMap<(Id, String), Vec<Id>>,
    pub requested: HashMap<(Id, String), Target>,
}

#[cfg(test)]
mod replay_test;
