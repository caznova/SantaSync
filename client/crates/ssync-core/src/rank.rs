//! Rank lookup without SQL OFFSET (which walks all skipped index entries).
//! A compressed binary prefix tree has one leaf per visible pin and at most one
//! branch per leaf. Pivots increase strictly; seek/update depth is bounded by
//! the byte length of a display name + id, not the number of pins.
use crate::{Result, index::corrupt};
use rusqlite::{Connection, OptionalExtension, params};
use ssync_format::Id;

#[derive(Clone, Copy)]
struct Split {
    row: i64,
    pivot: usize,
    low: i64,
    high: i64,
    right: bool,
}
impl Split {
    fn next(self) -> i64 {
        if self.right { self.high } else { self.low }
    }
    fn sibling(self) -> i64 {
        if self.right { self.low } else { self.high }
    }
}
fn bit(key: &[u8], at: usize) -> bool {
    key.get(at / 8).is_some_and(|v| v & (128 >> (at % 8)) != 0)
}
fn root(db: &Connection) -> Result<Option<i64>> {
    Ok(db
        .prepare_cached("SELECT rank_root FROM totals")?
        .query_row([], |r| r.get(0))?)
}
fn descend(db: &Connection, mut row: i64, key: &[u8]) -> Result<(Vec<Split>, i64, Vec<u8>)> {
    let mut path: Vec<Split> = vec![];
    let mut q = db.prepare_cached("SELECT pivot,lo,hi,key FROM pin_rank WHERE rowid=?")?;
    loop {
        let (pivot, lo, hi, leaf) = q.query_row([row], |r| {
            Ok((
                r.get::<_, Option<usize>>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<Vec<u8>>>(3)?,
            ))
        })?;
        match (pivot, lo, hi, leaf) {
            (None, None, None, Some(k)) => return Ok((path, row, k)),
            (Some(pivot), Some(low), Some(high), None)
                if path.last().is_none_or(|s| s.pivot < pivot) =>
            {
                let split = Split {
                    row,
                    pivot,
                    low,
                    high,
                    right: bit(key, pivot),
                };
                row = split.next();
                path.push(split);
            }
            _ => return Err(corrupt("pin rank tree")),
        }
    }
}
fn update_path(db: &Connection, path: &[Split], child: Option<i64>, delta: i64) -> Result<()> {
    match path.last() {
        Some(p) => {
            let sql = if p.right {
                "UPDATE pin_rank SET hi=? WHERE rowid=?"
            } else {
                "UPDATE pin_rank SET lo=? WHERE rowid=?"
            };
            db.prepare_cached(sql)?.execute(params![child, p.row])?;
        }
        None => {
            db.execute("UPDATE totals SET rank_root=?", [child])?;
        }
    }
    let mut size = db.prepare_cached("UPDATE pin_rank SET size=size+? WHERE rowid=?")?;
    for p in path {
        size.execute(params![delta, p.row])?;
    }
    Ok(())
}
fn insert(db: &Connection, id: &Id, key: &[u8]) -> Result<()> {
    let root = root(db)?;
    db.prepare_cached("INSERT INTO pin_rank(pin,key,size) VALUES(?,?,1)")?
        .execute(params![id, key])?;
    let leaf = db.last_insert_rowid();
    let Some(root) = root else {
        return update_path(db, &[], Some(leaf), 1);
    };
    let (path, last, other) = descend(db, root, key)?;
    // Keys are prefix-free: NFC UTF-8 name, NUL (forbidden in names), fixed-size id.
    let pivot = key
        .iter()
        .zip(other)
        .enumerate()
        .find_map(|(i, (a, b))| {
            let d = a ^ b;
            (d != 0).then(|| i * 8 + d.leading_zeros() as usize)
        })
        .ok_or_else(|| corrupt("duplicate pin rank key"))?;
    let i = path.partition_point(|p| p.pivot < pivot);
    let old = path.get(i).map_or(last, |p| p.row);
    let (lo, hi) = if bit(key, pivot) {
        (old, leaf)
    } else {
        (leaf, old)
    };
    db.prepare_cached(
        "INSERT INTO pin_rank(pivot,lo,hi,size) SELECT ?,?,?,size+1 FROM pin_rank WHERE rowid=?",
    )?
    .execute(params![pivot, lo, hi, old])?;
    update_path(db, &path[..i], Some(db.last_insert_rowid()), 1)
}
fn remove(db: &Connection, key: &[u8]) -> Result<()> {
    let root = root(db)?.ok_or_else(|| corrupt("empty pin rank tree"))?;
    let (mut path, leaf, found) = descend(db, root, key)?;
    if found != key {
        return Err(corrupt("missing pin rank key"));
    }
    db.prepare_cached("DELETE FROM pin_rank WHERE rowid=?")?
        .execute([leaf])?;
    let sibling = if let Some(parent) = path.pop() {
        db.prepare_cached("DELETE FROM pin_rank WHERE rowid=?")?
            .execute([parent.row])?;
        Some(parent.sibling())
    } else {
        None
    };
    update_path(db, &path, sibling, -1)
}
pub(super) fn flush(db: &Connection, stop: &std::sync::atomic::AtomicBool) -> Result<()> {
    loop {
        let ids = db
            .prepare_cached("SELECT id FROM dirty_rank LIMIT 128")?
            .query_map([], |r| r.get::<_, Id>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if ids.is_empty() {
            return Ok(());
        }
        for id in ids {
            crate::work::check(stop)?;
            let old = db
                .prepare_cached("SELECT key FROM pin_rank WHERE pin=?")?
                .query_row([id], |r| r.get::<_, Vec<u8>>(0))
                .optional()?;
            let new = db
                .prepare_cached("SELECT display FROM pins WHERE id=? AND visible=1")?
                .query_row([id], |r| r.get::<_, String>(0))
                .optional()?
                .map(|d| {
                    let mut k = d.into_bytes();
                    k.push(0);
                    k.extend_from_slice(&id);
                    k
                });
            if old != new {
                if let Some(k) = old {
                    remove(db, &k)?;
                }
                if let Some(k) = new {
                    insert(db, &id, &k)?;
                }
            }
            db.prepare_cached("DELETE FROM dirty_rank WHERE id=?")?
                .execute([id])?;
        }
    }
}
pub(super) fn at(db: &Connection, offset: u32) -> Result<Option<Id>> {
    let Some(mut row) = root(db)? else {
        return Ok(None);
    };
    let mut offset = u64::from(offset);
    let mut q=db.prepare_cached("SELECT n.pin,n.size,n.lo,n.hi,l.size,n.pivot FROM pin_rank n LEFT JOIN pin_rank l ON l.rowid=n.lo WHERE n.rowid=?")?;
    let mut prev = None;
    loop {
        let mut rows = q.query([row])?;
        let r = rows
            .next()?
            .ok_or_else(|| corrupt("missing pin rank row"))?;
        if offset >= r.get::<_, u64>(1)? {
            return Ok(None);
        }
        if let Some(id) = r.get::<_, Option<Id>>(0)? {
            return Ok(Some(id));
        }
        let pivot = r.get::<_, usize>(5)?;
        if prev.is_some_and(|p| p >= pivot) {
            return Err(corrupt("invalid pin rank pivot"));
        }
        prev = Some(pivot);
        let left = r.get::<_, u64>(4)?;
        row = if offset < left {
            r.get(2)?
        } else {
            offset -= left;
            r.get(3)?
        };
    }
}
