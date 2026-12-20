//! Batch distinct, previously unseen puts across adjacent records. The reducer still
//! sees preceding ops, and each file keeps its original authenticated source (seq, op).
//! Other records use the normal read/modify/write store (including conflict source tracking).
use super::*;
use rusqlite::params_from_iter;
use std::collections::HashMap;

struct Creates<'a, 'db> {
    base: &'a Store<'db>,
    slots: HashMap<Id, Option<usize>>,
    rows: Vec<(Node, u64, usize)>,
    seq: u64,
    last_dir: RefCell<Option<Node>>,
    op: usize,
}
impl NodeStore for Creates<'_, '_> {
    type Error = SsyncError;
    fn get(&self, id: &Id) -> Result<Option<Node>> {
        if let Some(slot) = self.slots.get(id) {
            return Ok(slot.map(|i| self.rows[i].0.clone()));
        }
        if let Some(n) = self.last_dir.borrow().as_ref().filter(|n| n.id == *id) {
            return Ok(Some(n.clone()));
        }
        let n = self.base.get(id)?;
        if n.as_ref().is_some_and(|n| n.kind == NodeKind::Dir) {
            self.last_dir.replace(n.clone());
        }
        Ok(n)
    }
    fn put(&mut self, n: Node) -> Result<()> {
        let slot = self
            .slots
            .get_mut(&n.id)
            .ok_or_else(|| corrupt("unexpected create id"))?;
        if slot.replace(self.rows.len()).is_some() {
            return Err(corrupt("duplicate create id"));
        }
        self.rows.push((n, self.seq, self.op));
        Ok(())
    }
}

// Identify records that must run alone. Look up candidate ids once for the
// whole group; a duplicate is a boundary even if its first put is rejected.
pub(super) fn boundaries(db: &Connection, records: &[Pending]) -> Result<Vec<bool>> {
    let mut blockers = vec![false; records.len()];
    let mut ids = HashMap::new();
    for (i, (_, record)) in records.iter().enumerate() {
        if record.ops.len() > 1000 {
            blockers[i] = true;
            continue;
        }
        for op in &record.ops {
            let Some(Kind::Put(p)) = &op.kind else {
                blockers[i] = true;
                continue;
            };
            let Ok(id) = Id::try_from(p.id.as_slice()) else {
                blockers[i] = true;
                continue;
            };
            if let std::collections::hash_map::Entry::Vacant(slot) = ids.entry(id) {
                slot.insert(i);
            } else {
                blockers[i] = true;
            }
        }
    }
    if !ids.is_empty() {
        let marks = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let mut stmt = db.prepare_cached(&format!("SELECT id FROM nodes WHERE id IN ({marks})"))?;
        for id in stmt.query_map(params_from_iter(ids.keys()), |r| r.get::<_, Id>(0))? {
            blockers[ids[&id?]] = true;
        }
    }
    Ok(blockers)
}

pub(super) fn create(
    store: &mut Store<'_>,
    records: &[Pending],
    warnings: &mut Vec<Warning>,
) -> Result<bool> {
    let count: usize = records.iter().map(|(_, r)| r.ops.len()).sum();
    let mut slots = HashMap::with_capacity(count);
    for op in records.iter().flat_map(|(_, r)| &r.ops) {
        let Some(Kind::Put(p)) = &op.kind else {
            return Err(corrupt("expected batched put"));
        };
        let id = Id::try_from(p.id.as_slice()).map_err(|_| corrupt("invalid batched id"))?;
        slots.insert(id, None);
    }
    let db = store.db;
    let mut creates = Creates {
        base: store,
        slots,
        rows: Vec::with_capacity(count),
        seq: 0,
        last_dir: RefCell::default(),
        op: 0,
    };
    for (entry, record) in records {
        creates.seq = entry.seq;
        for (i, op) in record.ops.iter().enumerate() {
            creates.op = i;
            apply(warnings, &mut creates, entry.seq, i, op)?;
        }
    }
    let rows = creates.rows;
    if rows.is_empty() {
        return Ok(false);
    }

    // Stage only the public index projection, never a plaintext FK. Heap and staging space
    // scale with one record, not the vault. No FTS or secondary indexes on the staging tables.
    const COLS: &str = "id,parent,name,display,folded,kind,mtime,seq,created,removed,visible,covered,src,op,size,mime,width,height,duration,taken,thumb";
    db.execute_batch(&format!("CREATE TEMP TABLE IF NOT EXISTS incoming AS SELECT {COLS} FROM nodes LIMIT 0;
        CREATE TEMP TABLE IF NOT EXISTS incoming_chunks AS SELECT node,idx,blob,plain_len FROM chunks LIMIT 0;"))?;
    let mut stage = db
        .prepare_cached("INSERT INTO incoming VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")?;
    let mut chunks = db.prepare_cached("INSERT INTO incoming_chunks VALUES(?,?,?,?)")?;
    let mut dirs = HashMap::new();
    let trash = crate::history::trash_root_id();
    for (n, seq, op) in rows {
        // Only existing nodes or the root can be explicitly pinned. For a new node flags are
        // exactly the parent's flags. A newly created parent must have appeared earlier.
        let (visible, mut covered) = match dirs.get(&n.parent_id) {
            Some(&f) => f,
            None => {
                let f = flags(db, &n.parent_id)?;
                dirs.insert(n.parent_id, f);
                f
            }
        };
        if n.id == trash || n.parent_id == trash {
            covered = false;
        }
        if n.kind == NodeKind::Dir {
            dirs.insert(n.id, (visible, covered));
        }
        let source = n.file.as_ref().map(|_| (seq, op));
        write_fields(&mut stage, &n, &n.name, visible, covered, source)?;
        if let Some(f) = n.file.as_ref() {
            write_chunks(&mut chunks, &n.id, f)?;
        }
    }
    // One statement journal and FTS segment batch rather than one per node. ORDER BY preserves
    // rowid (search order); local_bytes and all other indexes use the normal schema/triggers.
    db.prepare_cached(&format!(
        "INSERT INTO nodes({COLS}) SELECT {COLS} FROM incoming ORDER BY rowid"
    ))?
    .execute([])?;
    db.prepare_cached("INSERT INTO chunks(node,idx,blob,plain_len) SELECT node,idx,blob,plain_len FROM incoming_chunks")?.execute([])?;
    let mut dup = db.prepare_cached("SELECT DISTINCT parent,name FROM incoming AS s WHERE s.id!=?1 AND EXISTS(
        SELECT 1 FROM nodes AS n WHERE n.removed=0 AND n.parent=s.parent AND n.name=s.name AND n.id!=s.id AND n.id!=?1)")?;
    for group in dup.query_map([trash], |r| Ok((r.get(0)?, r.get(1)?)))? {
        store.dirty_names.insert(group?);
    }
    db.execute_batch("DELETE FROM incoming; DELETE FROM incoming_chunks;")?;
    Ok(true)
}
