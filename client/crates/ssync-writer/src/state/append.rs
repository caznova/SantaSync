use super::*;
use crate::{PathIssue, PathIssues, Writer, progress::Meter, source::Location};
use ssync_format::{LogRecord, record::op};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    os::unix::ffi::OsStringExt,
    path::PathBuf,
};

pub(crate) struct Receipt {
    pub src: i64,
    pub parent: Id,
    pub route: ssync_format::Hash,
    pub stamp: Stamp,
    pub node: Id,
    pub index: usize,
}
enum Witness {
    Confirmed,
    SourceChanged(Change),
    MissingBlob,
    OlderThanChange,
}

pub(crate) enum FolderWitness {
    /// Authenticated replay resolved every display component to this visible node.
    Explicit(usize),
    /// Mirrored source folder with a locally confirmed creation.
    Creation(Place, u64),
}

pub(crate) struct Folder {
    pub parent_id: Id,
    pub route: ssync_format::Hash,
    pub node: Id,
    pub parent_scope: Id,
    pub name: String,
    pub scope: Id,
    pub place: Place,
}
#[derive(PartialEq, Eq)]
pub(crate) struct FolderMemory {
    pub node: Id,
    pub scope: Id,
    pub seq: u64,
    pub record: Id,
}

impl FolderMemory {
    fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            scope: r.get(0)?,
            seq: u64::from_be_bytes(r.get(1)?),
            record: r.get(2)?,
            node: r.get(3)?,
        })
    }
}
impl State {
    pub fn prepare(
        &mut self,
        id: Id,
        head: u64,
        sealed: &[u8],
        receipts: &[Receipt],
        folders: &[Folder],
        paths: &mut FolderPaths,
    ) -> Result<HashSet<i64>> {
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO proposals(id,vault,head,repair) VALUES(?,?,?,?)",
            params![
                id,
                self.vault,
                head.to_be_bytes(),
                self.authenticated.repair
            ],
        )?;
        tx.execute(
            "INSERT INTO pending(vault,id,head,sealed,repair) VALUES(?,?,?,?,?)",
            params![
                self.vault,
                id,
                head.to_be_bytes(),
                sealed,
                self.authenticated.repair
            ],
        )?;
        {
            let mut insert =
                tx.prepare_cached("INSERT INTO receipts SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,content_generation FROM staging WHERE src=?2")?;
            for r in receipts {
                let loc = paths.file(r.index)?;
                if insert.execute(params![
                    id,
                    r.src,
                    r.stamp.sql_size()?,
                    r.stamp.ns.to_string(),
                    r.node,
                    r.stamp.identity(),
                    loc.root.as_os_str().as_encoded_bytes(),
                    loc.rel.as_os_str().as_encoded_bytes(),
                    loc.chain,
                    loc.canonical.as_os_str().as_encoded_bytes(),
                    r.route,
                    r.parent
                ])? != 1
                {
                    return Err(Error::State("prepared file has no stage".into()));
                }
            }
            let mut insert =
                tx.prepare_cached("INSERT INTO pending_folders VALUES(?,?,?,?,?,?,?)")?;
            for f in folders {
                insert.execute(params![
                    id,
                    f.parent_scope,
                    f.name,
                    f.scope,
                    paths.key(&tx, f.place)?,
                    f.node,
                    f.route
                ])?;
            }
        }
        tx.execute(
            "UPDATE installation SET undo_required=2,outstanding=?,answer_head=NULL WHERE id=1",
            [id],
        )?;
        // A sibling's failed prefix check may have fenced a prepared file while
        // it waited in this batch. Don't give the old stage today's generation.
        let fenced = tx.prepare_cached("SELECT r.src FROM receipts r JOIN sources s ON s.id=r.src WHERE r.record=? AND r.content_generation!=s.content_generation")?
            .query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        tx.commit()?;
        Ok(fenced)
    }

    pub fn node_memory(&self, node: Id) -> Result<Option<FolderMemory>> {
        Ok(self
            .db
            .prepare_cached("SELECT scope,seq,record,node FROM routes WHERE node=?")?
            .query_row([node], FolderMemory::read)
            .optional()?)
    }
    pub fn folder(&self, parent: Id, name: &str) -> Result<Option<FolderMemory>> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT scope,seq,record,node FROM folders WHERE parent_scope=? AND name=?",
            )?
            .query_row(params![parent, name], FolderMemory::read)
            .optional()?)
    }
    pub fn folder_damage(&self, parent: Id, name: &str) -> Result<Option<(u64, Id)>> {
        Ok(self.db.prepare_cached("SELECT seq,scope FROM damaged_folders WHERE parent_scope=? AND name=? ORDER BY seq DESC LIMIT 1")?
            .query_row(params![parent, name], |r| Ok((u64::from_be_bytes(r.get(0)?),r.get(1)?))).optional()?)
    }
    pub fn route_damage(
        &self,
        route: ssync_format::Hash,
        place: Place,
        paths: &mut FolderPaths,
    ) -> Result<Option<(u64, Id)>> {
        // Do not intern expanded paths on the ordinary, undamaged walk.
        if !self
            .db
            .prepare_cached("SELECT 1 FROM damaged_folders WHERE route=? LIMIT 1")?
            .exists([route])?
        {
            return Ok(None);
        }
        Ok(self
            .db
            .prepare_cached("SELECT seq,scope FROM damaged_folders WHERE route=? AND path=? ORDER BY seq DESC LIMIT 1")?
            .query_row(params![route, paths.key(&self.db, place)?], |r| {
                Ok((u64::from_be_bytes(r.get(0)?), r.get(1)?))
            })
            .optional()?)
    }
    // Another source may already have repaired this remote folder. Its record has
    // just authenticated, but it did not discharge this path's predecessor.
    pub fn revisit_folder(
        &self,
        witness: FolderWitness,
        route: ssync_format::Hash,
        paths: &mut FolderPaths,
    ) -> Result<Option<u64>> {
        let place = match witness {
            FolderWitness::Explicit(i) => Place::Explicit(i),
            FolderWitness::Creation(place, _) => place,
        };
        let seq = self.route_damage(route, place, paths)?.map(|(seq, _)| seq);
        if let Some(seq) = seq
            && !matches!(witness, FolderWitness::Creation(_, created) if created <= seq)
            && self.authenticated.repair
        {
            if let Some(loc) = paths.location(place)?
                && let Err(change) = loc.still_directory()
            {
                self.record_change(change)?;
                return Ok(Some(seq));
            }
            self.db.execute(
                "DELETE FROM damaged_folders WHERE route=? AND path=?",
                params![route, paths.key(&self.db, place)?],
            )?;
            return Ok(None);
        }
        Ok(seq)
    }

    pub fn unavailable_file(&self, parent: Id, path: &Path, stamp: Stamp) -> Result<Option<u64>> {
        let ptr = self.db.prepare_cached("SELECT seq,record FROM imported i JOIN sources s ON i.src=s.id WHERE s.vault=? AND i.parent=? AND s.path=? AND i.size=? AND i.ns=?")?.query_row(params![self.vault,parent,path.as_os_str().as_encoded_bytes(),stamp.sql_size()?,stamp.ns.to_string()], |r| Ok((u64::from_be_bytes(r.get(0)?),r.get::<_,Id>(1)?))).optional()?;
        Ok(match ptr {
            Some((seq, id)) if self.authenticated.records.get(seq)? != Some(id) => Some(seq),
            _ => None,
        })
    }
    // Blob checks precede every source check. Expand one durable location at a time,
    // retaining only the decision and fixed-size identity for the acknowledgement.
    fn pending_sources(
        &mut self,
        record: Id,
        missing: &HashSet<Vec<u8>>,
    ) -> Result<Vec<(i64, Id, Witness)>> {
        let tx = self.db.transaction()?;
        let mut get = tx.prepare_cached("SELECT src,root,rel,chain,size,ns,identity,canonical,node FROM receipts WHERE record=?")?;
        let mut rows = get.query([record])?;
        let mut decisions = Vec::new();
        let recovered = &mut std::sync::Arc::get_mut(&mut self.authenticated)
            .expect("before workers")
            .recovered;
        while let Some(r) = rows.next()? {
            let ident: [u8; 32] = r.get(6)?;
            let loc = Location {
                root: OsString::from_vec(r.get(1)?).into(),
                rel: OsString::from_vec(r.get(2)?).into(),
                chain: r.get(3)?,
                canonical: OsString::from_vec(r.get(7)?).into(),
            };
            let stamp = Stamp {
                size: r.get(4)?,
                ns: r.get::<_, String>(5)?.parse().map_err(|_| Error::Corrupt)?,
                dev: u64::from_be_bytes(ident[..8].try_into().unwrap()),
                ino: u64::from_be_bytes(ident[8..16].try_into().unwrap()),
                change_ns: i128::from_be_bytes(ident[16..].try_into().unwrap()),
            };
            let src = r.get(0)?;
            let node: Id = r.get(8)?;
            recovered.insert(src, stamp);
            let witness = if let Err(change) = loc.matches(stamp) {
                // Do not collect expanded failed prefixes for the whole batch.
                record_change(&tx, self.vault, change)?;
                Witness::OlderThanChange
            } else if missing.contains(node.as_slice()) {
                Witness::MissingBlob
            } else {
                Witness::Confirmed
            };
            decisions.push((src, node, witness));
        }
        drop(rows);
        drop(get);
        tx.commit()?;
        Ok(decisions)
    }

    pub fn pending_ids(&self) -> Result<HashMap<Id, Option<(u64, ssync_format::Hash)>>> {
        Ok(self
            .db
            .prepare_cached("SELECT id FROM pending WHERE vault=?")?
            .query_map([self.vault], |r| Ok((r.get(0)?, None)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Replay is the only authority on old POSTs. No path from here calls append_log.
    pub fn reconcile(&mut self, writer: &Writer, head: u64, meter: &Meter) -> Result<()> {
        let pending = std::mem::take(
            &mut std::sync::Arc::get_mut(&mut self.authenticated)
                .expect("before workers")
                .pending,
        );
        for (id, observed) in replay_order(pending) {
            let Some((seq, digest)) = observed else {
                // The files are new work. Keep a read-only watch until Expect-Head proves a
                // late arrival impossible, even if the replacement POST loses the race.
                let tx = self.db.transaction()?;
                if tx.execute(
                    "UPDATE pending SET watching=1 WHERE id=? AND watching=0",
                    [id],
                )? != 0
                {
                    tx.execute("UPDATE sources SET generation=generation+1 WHERE id IN (SELECT src FROM receipts WHERE record=?)",[id])?;
                }
                tx.execute(
                    "DELETE FROM proposals WHERE id=? AND head<?",
                    params![id, head.to_be_bytes()],
                )?;
                tx.commit()?;
                continue;
            };
            let sealed: Vec<u8> =
                self.db
                    .query_row("SELECT sealed FROM pending WHERE id=?", [id], |r| r.get(0))?;
            if self.authenticated.records.get(seq)? != Some(id)
                || blake3::hash(&sealed).as_bytes() != &digest
            {
                let tx = self.db.transaction()?;
                tx.execute(
                    "INSERT INTO undo_diagnoses VALUES(?,?)",
                    params![id, seq.to_be_bytes()],
                )?;
                diagnose(&tx, id, seq.to_be_bytes())?;
                tx.commit()?;
                continue;
            }
            let record = ssync_format::open_record(&writer.log_key, &writer.vault, &id, &sealed)?;
            let mut missing = HashSet::new();
            for o in &record.ops {
                if let Some(op::Kind::Put(p)) = &o.kind
                    && let Some(f) = &p.file
                {
                    for blob in f
                        .chunk_ids
                        .as_chunks::<32>()
                        .0
                        .iter()
                        .map(|b| b.as_slice())
                        .chain(f.thumb.iter().map(|t| t.blob_id.as_slice()))
                    {
                        if !writer
                            .remote
                            .has_blob(blob.try_into().map_err(|_| Error::Corrupt)?)?
                        {
                            missing.insert(p.id.clone());
                        }
                    }
                }
            }
            let decisions = self.pending_sources(id, &missing)?;
            let confirmed = self.confirm(id, seq, record.device_counter, decisions.into_iter().map(Ok), false)?;
            count_ops(meter, &record, |id| confirmed.contains::<[u8]>(id));
        }
        std::sync::Arc::get_mut(&mut self.authenticated)
            .expect("before workers")
            .has_damaged_files = self
            .db
            .prepare_cached("SELECT 1 FROM damaged_files LIMIT 1")?
            .exists([])?;
        Ok(())
    }

    pub fn report_damage(&self, source: &Path, failed: &mut PathIssues) -> Result<()> {
        let mut stmt=self.db.prepare_cached("SELECT s.path,d.seq,NULL FROM damaged_files d JOIN sources s ON s.id=d.src UNION ALL SELECT NULL,seq,path FROM damaged_folders")?;
        let issues = stmt.query_map([], |r| {
            let path = match r.get::<_, Option<i64>>(2)? {
                Some(id) => folder_paths::expand(&self.db, id)?,
                None => PathBuf::from(OsString::from_vec(r.get(0)?)),
            };
            let seq = u64::from_be_bytes(r.get(1)?);
            Ok(PathIssue::new(
                path.strip_prefix(source).unwrap_or(&path),
                format!("seq {seq}: pending record unavailable or unauthenticated (use --repair)"),
            ))
        })?;
        failed.merge(issues)?;
        Ok(())
    }

    pub fn forget(&mut self, id: Id, head: Option<u64>) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute("DELETE FROM proposals WHERE id=?", [id])?;
        tx.execute(
            "UPDATE installation SET undo_required=0,outstanding=NULL,answer_head=? WHERE id=1",
            [head.map(u64::to_be_bytes)],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn acknowledge(
        &mut self,
        id: Id,
        seq: u64,
        record: &LogRecord,
        decisions: impl IntoIterator<Item = Result<(i64, Id, std::result::Result<(), Change>)>>,
        meter: &Meter,
    ) -> Result<HashSet<Id>> {
        count_ops(meter, record, |_| true);
        let decisions = decisions.into_iter().map(|item| {
            let (src, node, valid) = item?;
            Ok((
                src,
                node,
                match valid {
                    Ok(()) => Witness::Confirmed,
                    Err(change) => Witness::SourceChanged(change),
                },
            ))
        });
        self.confirm(id, seq, record.device_counter, decisions, true)
    }
    fn confirm(
        &mut self,
        id: Id,
        seq: u64,
        counter: u64,
        decisions: impl IntoIterator<Item = Result<(i64, Id, Witness)>>,
        from_this_run: bool,
    ) -> Result<HashSet<Id>> {
        let tx = self.db.transaction()?;
        let repair: bool =
            tx.query_row("SELECT repair FROM pending WHERE id=?", [id], |r| r.get(0))?;
        // Finish *all* checks before discharging any repair. A later failed prefix
        // can disprove an earlier sibling in this ACK. Only fixed-size IDs survive.
        let mut candidates = Vec::new();
        for decision in decisions {
            let (src, node, witness) = decision?;
            match witness {
                Witness::Confirmed => {
                    candidates.push((src, node));
                    continue;
                }
                Witness::SourceChanged(change) => record_change(&tx, self.vault, change)?,
                Witness::MissingBlob => {
                    tx.prepare_cached("UPDATE sources SET generation=generation+1 WHERE id=?")?
                        .execute([src])?;
                }
                Witness::OlderThanChange => (),
            }
            tx.prepare_cached("DELETE FROM receipts WHERE record=? AND src=?")?
                .execute(params![id, src])?;
        }
        let mut confirmed = HashSet::new();
        for (src, node) in candidates {
            if tx.prepare_cached("INSERT OR REPLACE INTO imported SELECT r.src,r.size,r.ns,r.node,?,r.record,r.identity,r.parent,s.generation FROM receipts r JOIN sources s ON r.src=s.id WHERE r.record=? AND r.src=? AND r.content_generation=s.content_generation")?.execute(params![seq.to_be_bytes(),id,src])? != 0 {
                if repair {
                    tx.prepare_cached("DELETE FROM damaged_files WHERE src=?1 AND route=(SELECT route FROM receipts WHERE src=?1 AND record=?2) AND seq<?3")?.execute(params![src,id,seq.to_be_bytes()])?;
                }
                // Complete this receipt while its witness is current. Don't build
                // a SQL temp set of batch keys, even for the ordinary ACK path.
                // Retiring the fence must not make pre-change size/mtime receipts usable again.
                tx.prepare_cached("DELETE FROM imported WHERE src=?1 AND parent=(SELECT parent FROM receipts WHERE record=?2 AND src=?1) AND generation<(SELECT generation FROM sources WHERE id=?1)")?.execute(params![src,id])?;
                tx.prepare_cached("DELETE FROM staging WHERE src=?")?
                    .execute([src])?;
                confirmed.insert(node);
            } else {
                tx.execute(
                    "DELETE FROM receipts WHERE record=? AND src=?",
                    params![id, src],
                )?;
            }
        }
        tx.execute(
            "UPDATE installation SET counter=max(counter,?) WHERE id=1",
            [counter.to_be_bytes()],
        )?;
        if repair {
            let mut select =
                tx.prepare_cached("SELECT path,route FROM pending_folders WHERE record=?")?;
            let mut folders = select.query([id])?;
            let mut clear = tx
                .prepare_cached("DELETE FROM damaged_folders WHERE path=? AND route=? AND seq<?")?;
            while let Some(row) = folders.next()? {
                clear.execute(params![
                    row.get::<_, i64>(0)?,
                    row.get::<_, ssync_format::Hash>(1)?,
                    seq.to_be_bytes()
                ])?;
            }
        }
        publish_folders(&tx, id, seq)?;
        if from_this_run {
            // Keep the existing witnesses until no later POST can force an undo.
            // An answered proposal is not an active pending ID.
            tx.execute("UPDATE proposals SET answered=(SELECT sealed FROM pending WHERE id=?1) WHERE id=?1", [id])?;
            tx.execute("DELETE FROM pending WHERE id=?", [id])?;
        } else {
            tx.execute("DELETE FROM proposals WHERE id=?", [id])?;
        }
        tx.commit()?;
        Ok(confirmed)
    }
}
// Neither unreadable nor different bytes prove that the proposed nodes exist.
// Also used on the starting snapshot: no expanded paths in the undo journal.
pub(super) fn diagnose(tx: &Connection, id: Id, seq: [u8; 8]) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO damaged_files SELECT src,route,? FROM receipts WHERE record=?",
        params![seq, id],
    )?;
    tx.execute("INSERT OR IGNORE INTO damaged_folders SELECT parent_scope,name,path,?,scope,route FROM pending_folders WHERE record=?",params![seq,id])?;
    tx.execute("DELETE FROM proposals WHERE id=?", [id])?;
    Ok(())
}

type PendingObservation = (Id, Option<(u64, ssync_format::Hash)>);

// Missing intents can request a fresh import. Apply those first, then apply the
// server's observations in log order; confirmation, not map order, decides.
fn replay_order(pending: impl IntoIterator<Item = PendingObservation>) -> Vec<PendingObservation> {
    let mut ordered: Vec<_> = pending.into_iter().collect();
    ordered.sort_unstable_by_key(|(id, seen)| (seen.map(|(seq, _)| seq), *id));
    ordered
}

fn count_ops(meter: &Meter, record: &LogRecord, confirmed: impl Fn(&[u8]) -> bool) {
    meter.update(|progress| {
        for o in &record.ops {
            if let Some(op::Kind::Put(p)) = &o.kind
                && let Some(f) = &p.file
                && confirmed(&p.id)
            {
                progress.files_acked += 1;
                progress.bytes_acked += f.size;
                progress.thumbnails_acked += u64::from(f.thumb.is_some());
            }
        }
    });
}
fn publish_folders(tx: &Connection, id: Id, seq: u64) -> Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO routes SELECT node,scope,?,record,route FROM pending_folders WHERE record=?",params![seq.to_be_bytes(),id])?;
    tx.execute("INSERT OR REPLACE INTO folders SELECT parent_scope,name,scope,?,record,node FROM pending_folders WHERE record=?",params![seq.to_be_bytes(),id])?;
    Ok(())
}

#[test]
fn ack_does_not_confirm_a_sibling_before_consuming_the_batches_prefix_failure() {
    let dir = tempfile::tempdir().unwrap();
    let vault = [1; 16];
    let id = [2u8; 16];
    let mut state = State::open(dir.path(), vault, &LocalKey::from_bytes(&[3; 32])).unwrap();
    let tx = state.db.transaction().unwrap();
    tx.execute(
        "INSERT INTO proposals(id,vault,head,repair) VALUES(?,?,zeroblob(8),1)",
        params![id, vault],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO pending(vault,id,head,sealed,repair) VALUES(?,?,zeroblob(8),x'01',1)",
        params![vault, id],
    )
    .unwrap();
    for src in [1, 2] {
        let path = format!("/trip/{src}");
        tx.execute(
            "INSERT INTO sources(id,vault,path) VALUES(?,?,?)",
            params![src, vault, path.as_bytes()],
        )
        .unwrap();
        tx.execute("INSERT INTO receipts VALUES(?,?,1,'0',?,zeroblob(32),x'2f',?,zeroblob(32),x'2f',zeroblob(32),zeroblob(16),0)", params![id,src,[src as u8;16],path.as_bytes()]).unwrap();
        tx.execute(
            "INSERT INTO damaged_files VALUES(?,zeroblob(32),?)",
            params![src, 1u64.to_be_bytes()],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let confirmed = state
        .confirm(
            id,
            2,
            1,
            [
                Ok((1, [1; 16], Witness::Confirmed)),
                Ok((
                    2,
                    [2; 16],
                    Witness::SourceChanged(Change::Tree("/trip".into())),
                )),
            ],
            true,
        )
        .unwrap();
    assert!(
        confirmed.is_empty(),
        "counted a repair from before this ACK's prefix failure"
    );
    assert_eq!(
        state
            .db
            .query_row("SELECT count(*) FROM damaged_files", [], |r| r
                .get::<_, usize>(0))
            .unwrap(),
        2
    );
}

#[test]
fn acknowledge_propagates_decision_error_and_preserves_journal_state() {
    let dir = tempfile::tempdir().unwrap();
    let vault = [1; 16];
    let id = [2u8; 16];
    let mut state = State::open(dir.path(), vault, &LocalKey::from_bytes(&[3; 32])).unwrap();
    let tx = state.db.transaction().unwrap();
    tx.execute(
        "INSERT INTO proposals(id,vault,head,repair) VALUES(?,?,zeroblob(8),0)",
        params![id, vault],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO pending(vault,id,head,sealed,repair) VALUES(?,?,zeroblob(8),x'01',0)",
        params![vault, id],
    )
    .unwrap();
    for src in [1, 2] {
        let path = format!("/trip/{src}");
        tx.execute(
            "INSERT INTO sources(id,vault,path) VALUES(?,?,?)",
            params![src, vault, path.as_bytes()],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO receipts VALUES(?,?,1,'0',?,zeroblob(32),x'2f',?,zeroblob(32),x'2f',zeroblob(32),zeroblob(16),0)",
            params![id, src, [src as u8; 16], path.as_bytes()],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    // A negative witness for src 1 really writes (generation bump + receipt
    // delete) before the second decision fails; total_changes survives rollback.
    let decisions = [
        Ok((1, [1; 16], Err(Change::Leaf("/trip/1".into())))),
        Err(Error::Corrupt),
    ];
    let generations = |state: &State| -> (i64, i64) {
        state
            .db
            .query_row(
                "SELECT generation,content_generation FROM sources WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    let writes_before = state.db.total_changes();
    let err = crate::progress::measured(&|_| {}, |meter| {
        state.acknowledge(id, 2, &LogRecord::default(), decisions, meter)
    })
    .unwrap_err();
    assert!(matches!(err, Error::Corrupt), "{err:?}");
    let pending: usize = state
        .db
        .query_row("SELECT count(*) FROM pending WHERE id=?", [id], |r| r.get(0))
        .unwrap();
    let proposals: usize = state
        .db
        .query_row("SELECT count(*) FROM proposals WHERE id=?", [id], |r| r.get(0))
        .unwrap();
    let receipts: usize = state
        .db
        .query_row("SELECT count(*) FROM receipts WHERE record=?", [id], |r| r.get(0))
        .unwrap();
    let imported: usize = state
        .db
        .query_row("SELECT count(*) FROM imported", [], |r| r.get(0))
        .unwrap();
    assert_eq!((pending, proposals, receipts, imported), (1, 1, 2, 0));
    assert_eq!(
        state.db.total_changes() - writes_before,
        2,
        "the negative witness was not written before the decision error"
    );
    assert_eq!(generations(&state), (0, 0), "partial ACK was not rolled back");
    let journal: usize = state
        .db
        .query_row(
            "SELECT count(*) FROM receipts r JOIN proposals p ON p.id=r.record JOIN pending n ON n.id=p.id WHERE r.record=? AND r.src=1 AND p.answered IS NULL",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(journal, 1, "rolled-back receipt or unanswered journal lost");

    // Next run: the pending record is replayed and each receipt re-statted.
    // /trip does not exist, so nothing may be confirmed and the journal retires.
    let replayed = state.pending_sources(id, &HashSet::new()).unwrap();
    assert_eq!(replayed.len(), 2);
    assert!(
        !replayed
            .iter()
            .any(|(_, _, w)| matches!(w, Witness::Confirmed))
    );
    let confirmed = state
        .confirm(id, 2, 0, replayed.into_iter().map(Ok), false)
        .unwrap();
    assert!(confirmed.is_empty());
    let left: usize = state
        .db
        .query_row(
            "SELECT (SELECT count(*) FROM pending)+(SELECT count(*) FROM proposals)+(SELECT count(*) FROM receipts)+(SELECT count(*) FROM imported)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn every_pending_input_order_ends_with_log_confirmations() {
    let lost = ([3; 16], None);
    let earlier = ([2; 16], Some((1, [0; 32])));
    let later = ([1; 16], Some((2, [0; 32])));
    for input in [
        [lost, earlier, later],
        [lost, later, earlier],
        [earlier, lost, later],
        [earlier, later, lost],
        [later, earlier, lost],
        [later, lost, earlier],
    ] {
        assert_eq!(replay_order(input), [lost, earlier, later]);
    }
}

// One deterministic offline check for the indexed (seq,id) table that replaced the
// per-record RAM collections: lookup hits, duplicate rejection, missing records and
// the exact recovery decisions those lookups gate.
#[test]
fn records_index_gates_lookups_duplicates_and_recovery_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let vault = [1; 16];
    let key = LocalKey::from_bytes(&[3; 32]);
    let mut state = State::open(dir.path(), vault, &key).unwrap();
    let mut store = crate::replay::ReplayStore::open(dir.path(), &key).unwrap();
    let records = store.records();
    let a: Id = [4; 16];
    let b: Id = [5; 16];
    assert!(store.record(7, a).unwrap());
    assert!(!store.record(8, a).unwrap(), "repeated record id rejected");
    assert!(store.record(8, b).unwrap());
    assert_eq!(records.get(7).unwrap(), Some(a), "lookup hit");
    assert_eq!(records.get(8).unwrap(), Some(b), "ordering keyed by seq");
    assert_eq!(records.get(9).unwrap(), None, "missing record");
    let auth = crate::journal::Authenticated {
        records: records.clone(),
        ..Default::default()
    };

    let stamp = Stamp {
        size: 1,
        ns: 0,
        change_ns: 0,
        dev: 1,
        ino: 1,
    };
    let parent: Id = [6; 16];
    let tx = state.db.transaction().unwrap();
    for (src, path, seq, record) in [
        (1i64, "/f", 7u64, a),
        (2, "/f2", 9, b),
        (3, "/f3", 8, a),
    ] {
        tx.execute(
            "INSERT INTO sources(id,vault,path,size,ns) VALUES(?,?,?,?,?)",
            params![src, vault, path.as_bytes(), 1i64, "0"],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO imported VALUES(?,?,?,?,?,?,?,?,?)",
            params![src, 1i64, "0", [src as u8; 16], seq.to_be_bytes(), record, [0u8; 32], parent, 0i64],
        )
        .unwrap();
    }
    tx.commit().unwrap();

    // Authenticated receipt stays exactly Unchanged; a missing record is
    // Unreadable at that seq; a seq authenticated to a different id likewise.
    let decision =
        crate::journal::Journal::existing(&state.db, 1, Destination { node: parent, route: [0; 32] }, stamp, &auth)
            .unwrap();
    assert!(matches!(decision, Some(crate::journal::Decision::Unchanged(_))));
    for (src, seq) in [(2i64, 9u64), (3, 8)] {
        let decision = crate::journal::Journal::existing(
            &state.db,
            src,
            Destination { node: parent, route: [0; 32] },
            stamp,
            &auth,
        )
        .unwrap();
        assert!(matches!(decision, Some(crate::journal::Decision::Unreadable(s)) if s == seq));
    }

    // --repair fall-through: the staged upload resumes when the record is missing.
    let tx = state.db.transaction().unwrap();
    tx.execute(
        "INSERT INTO staging VALUES(?,?,?,?,?,?,?)",
        params![2i64, 1i64, "0", stamp.identity(), [9u8; 32], parent, 0i64],
    )
    .unwrap();
    tx.commit().unwrap();
    let repair = crate::journal::Authenticated {
        records: records.clone(),
        repair: true,
        ..Default::default()
    };
    let decision = crate::journal::Journal::existing(
        &state.db,
        2,
        Destination { node: parent, route: [0; 32] },
        stamp,
        &repair,
    )
    .unwrap();
    match decision {
        Some(crate::journal::Decision::Upload(stage)) => assert!(stage.resumed),
        _ => panic!("repair must resume the staged upload"),
    }

    // Recovery: a receipt whose record is missing becomes unavailable at its seq,
    // and a pending record replayed at a missing seq gets exactly one undo.
    state.authenticated = std::sync::Arc::new(auth);
    assert_eq!(
        state.unavailable_file(parent, Path::new("/f2"), stamp).unwrap(),
        Some(9)
    );
    assert_eq!(
        state.unavailable_file(parent, Path::new("/f"), stamp).unwrap(),
        None
    );
    let id: Id = [8; 16];
    state
        .db
        .execute(
            "INSERT INTO proposals(id,vault,head,repair) VALUES(?,?,zeroblob(8),0)",
            params![id, vault],
        )
        .unwrap();
    state
        .db
        .execute(
            "INSERT INTO pending(vault,id,head,sealed,repair) VALUES(?,?,zeroblob(8),x'01',0)",
            params![vault, id],
        )
        .unwrap();
    state.authenticated = std::sync::Arc::new(crate::journal::Authenticated {
        records,
        pending: HashMap::from([(id, Some((9, *blake3::hash(&[1u8]).as_bytes())))]),
        ..Default::default()
    });
    let remote = ssync_net::MemoryRemote::new();
    let (writer, _) = Writer::create(&remote, "test").unwrap();
    crate::progress::measured(&|_| {}, |meter| {
        state.reconcile(&writer, 3, meter).unwrap()
    });
    let undos: usize = state
        .db
        .query_row("SELECT count(*) FROM undo_diagnoses WHERE record=?", [id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(undos, 1, "missing record must undo exactly");
}
