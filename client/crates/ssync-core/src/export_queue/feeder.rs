//! Streamed directory feeder. Walks the vault subtree of a `Tree` job into the
//! journal one bounded page of children at a time, in the listing order of
//! `children_after` (`kind,name,display,id`), with the keyset cursor kept in
//! the directory row. A restart resumes where the cursor stopped; the tree is
//! never materialized in memory. Each fed file is bound to the version
//! `(src, op)` and the display name it had when the page was read.
use super::store;
use crate::{Request, Result, Vault, index::corrupt, work};
use rusqlite::{Connection, params};
use ssync_format::Id;

/// Children read per page; the same bound as a browsing page of a large folder.
pub(super) const PAGE: usize = 256;
/// One child row: id, kind, name, display, source seq, op, size.
type Child = (Id, i64, String, String, Option<i64>, Option<i64>, u64);

impl Vault {
    /// Feeds at most one page. `Ok(true)`: every directory has been walked.
    pub(super) fn export_feed(&self, request: &Request, job: u64) -> Result<bool> {
        self.work(
            request,
            |_| Ok(()),
            move |disk, (), stop| {
                work::check(stop)?;
                let complete = page(&mut disk.db, job)?;
                if complete {
                    store::set_feeding(&disk.db, job, false)?;
                }
                Ok(complete)
            },
            |_, r| Ok(r),
        )
    }
}

fn page(db: &mut Connection, job: u64) -> Result<bool> {
    let tx = db.transaction()?;
    let Some(walk) = store::next_unwalked(&tx, job)? else {
        return Ok(true);
    };
    let tag: String = tx.query_row("SELECT staging FROM export_jobs WHERE id=?1", [job], |r| {
        r.get(0)
    })?;
    let mut stmt = tx.prepare_cached(
        "SELECT id,kind,name,display,src,op,size FROM nodes
         WHERE visible=1 AND parent=?1 AND (kind,name,display,id)>(?2,?3,?4,?5)
         ORDER BY kind,name,display,id LIMIT ?6",
    )?;
    let rows: Vec<Child> = stmt
        .query_map(
            params![
                walk.node,
                walk.after_kind,
                walk.after_name,
                walk.after_display,
                walk.after_id,
                PAGE as u32
            ],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);
    let mut last: Option<(i64, String, String, Id)> = None;
    let mut dir_rows = store::dir_count(&tx, job)?;
    for (id, kind, name, display, src, op, size) in &rows {
        match kind {
            1 => {
                store::insert_dir(&tx, job, dir_rows, walk.row, id, display)?;
                dir_rows += 1;
            }
            2 => {
                let (src, op) = zip(*src, *op)?;
                let row = store::next_row(&tx, job)?;
                store::insert_entry(
                    &tx,
                    job,
                    row,
                    Some(walk.row),
                    id,
                    src,
                    op,
                    display,
                    *size,
                    &format!("{tag}.{row}.part"),
                )?;
            }
            _ => return Err(corrupt("node kind")),
        }
        last = Some((*kind, name.clone(), display.clone(), *id));
    }
    if let Some((kind, name, display, id)) = last {
        store::set_cursor(&tx, job, walk.row, kind, &name, &display, &id)?;
    }
    if rows.len() < PAGE {
        store::set_walked(&tx, job, walk.row)?;
    }
    tx.commit()?;
    Ok(false)
}

fn zip(src: Option<i64>, op: Option<i64>) -> Result<(i64, i64)> {
    match (src, op) {
        (Some(src), Some(op)) => Ok((src, op)),
        _ => Err(corrupt("visible file without source")),
    }
}
