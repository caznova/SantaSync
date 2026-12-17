//! Folder batches refer back to the scan or the explicit --to components. Persist the
//! paths needed for interrupted diagnostics the same way: one parent and one basename.
use super::*;
use crate::source::{Location, Source, Tree};
use std::{
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStringExt,
    path::PathBuf,
};

#[derive(Clone, Copy)]
pub(crate) enum Place {
    Scanned(usize),  // one-based directory index, zero = pinned source root
    Explicit(usize), // length of --to prefix
}

pub(crate) struct FolderPaths<'a> {
    source: &'a Source,
    tree: &'a Tree,
    dest: &'a [String],
    scan_ids: Vec<i64>,
    dest_ids: Vec<i64>,
}
impl<'a> FolderPaths<'a> {
    pub fn new(source: &'a Source, tree: &'a Tree, dest: &'a [String]) -> Self {
        Self {
            source,
            tree,
            dest,
            scan_ids: vec![0; tree.dir_count() + 1],
            dest_ids: vec![0; dest.len() + 1],
        }
    }
    pub fn file(&self, index: usize) -> Result<Location> {
        let entry = self.tree.file(index)?;
        self.tree.locate(self.source, &entry)
    }
    pub fn location(&self, place: Place) -> Result<Option<Location>> {
        Ok(match place {
            Place::Scanned(i) => Some(self.tree.directory(self.source, i)?),
            Place::Explicit(_) => None,
        })
    }
    pub fn child_route(
        &self,
        parent: ssync_format::Hash,
        stored: &str,
        place: Place,
    ) -> ssync_format::Hash {
        let name = match place {
            Place::Explicit(i) => &self.dest[i - 1],
            Place::Scanned(_) => stored,
        };
        *blake3::Hasher::new()
            .update(&parent)
            .update(name.as_bytes())
            .finalize()
            .as_bytes()
    }
    pub fn key(&mut self, db: &Connection, place: Place) -> Result<i64> {
        let (mut i, ids, root) = match place {
            Place::Scanned(i) => (i, &mut self.scan_ids, &*self.source.root),
            Place::Explicit(i) => (i, &mut self.dest_ids, Path::new("/")),
        };
        if ids[i] != 0 {
            return Ok(ids[i]);
        }
        let mut parents = Vec::new();
        while i != 0 && ids[i] == 0 {
            parents.push(i);
            i = match place {
                Place::Scanned(_) => self.tree.dir(i - 1)?.parent,
                Place::Explicit(_) => i - 1,
            };
        }
        if ids[i] == 0 {
            let mut parent = 0;
            for name in root {
                parent = intern(db, parent, name)?;
            }
            ids[i] = parent;
        }
        let mut parent = ids[i];
        for i in parents.into_iter().rev() {
            parent = match place {
                Place::Scanned(_) => intern(db, parent, &self.tree.dir(i - 1)?.base)?,
                Place::Explicit(_) => intern(db, parent, OsStr::new(&self.dest[i - 1]))?,
            };
            ids[i] = parent;
        }
        Ok(parent)
    }
}
fn intern(db: &Connection, parent: i64, name: &OsStr) -> Result<i64> {
    let key = params![parent, name.as_encoded_bytes()];
    if let Some(id) = db
        .prepare_cached("SELECT id FROM folder_paths WHERE parent=? AND name=?")?
        .query_row(key, |r| r.get(0))
        .optional()?
    {
        return Ok(id);
    }
    db.prepare_cached("INSERT INTO folder_paths(parent,name) VALUES(?,?)")?
        .execute(key)?;
    Ok(db.last_insert_rowid())
}
pub(super) fn expand(db: &Connection, mut id: i64) -> rusqlite::Result<PathBuf> {
    let mut get = db.prepare_cached("SELECT parent,name FROM folder_paths WHERE id=?")?;
    let mut parts = Vec::new();
    while id != 0 {
        let (parent, name): (i64, Vec<u8>) = get.query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if parent >= id || parent < 0 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        parts.push(OsString::from_vec(name));
        id = parent;
    }
    Ok(parts.into_iter().rev().collect())
}
