use crate::{
    PinInfo, PinProgress, Request, Result, SsyncError, StorageStats, Vault,
    blobs::{Batch, FetchError, FetchResult, FileReader, Part, Removal},
    browse::{kind, parse},
    focus::{WINDOW, WINDOW_BYTES},
    index::{cascade, explicit, flags},
};
use rusqlite::{OptionalExtension, params};
use ssync_format::{Hash, Id, ROOT_ID};
use std::io;

const FAILURE_LIMIT: usize = 256;

impl crate::Disk {
    // A sync unrelated to the visible pinned versions must not cancel a download.
    // Track membership/version changes in the reducer transaction (including folder
    // cascades), not in per-blob scans of a possibly half-million-file pinned tree.
    fn watch_pins(&mut self) -> Result<()> {
        if !self.watching_pins {
            // Additive encrypted projection, populated once per store. Triggers
            // keep it current even between pin steps and across reopen/moves.
            let exists: bool = self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='pin_ready')",
                [],
                |r| r.get(0),
            )?;
            if !exists {
                let tx = self.db.transaction()?;
                tx.execute_batch("CREATE TABLE pin_ready(id BLOB PRIMARY KEY, parent BLOB NOT NULL) WITHOUT ROWID;
                    CREATE INDEX pin_ready_parent ON pin_ready(parent,id);
                    INSERT INTO pin_ready SELECT q.id,n.parent FROM queued q JOIN nodes n ON n.id=q.id;
                    CREATE TRIGGER pin_ready_insert AFTER INSERT ON queued BEGIN
                        INSERT INTO pin_ready SELECT new.id,parent FROM nodes WHERE id=new.id; END;
                    CREATE TRIGGER pin_ready_delete AFTER DELETE ON queued BEGIN
                        DELETE FROM pin_ready WHERE id=old.id; END;
                    CREATE TRIGGER pin_ready_move AFTER UPDATE OF parent ON nodes BEGIN
                        UPDATE pin_ready SET parent=new.parent WHERE id=new.id; END;")?;
                tx.commit()?;
            }
            self.db.execute_batch("CREATE TEMP TABLE pin_change(mark INTEGER PRIMARY KEY);
                CREATE TEMP TRIGGER explicit_visibility AFTER UPDATE OF visible ON main.pins
                WHEN old.visible != new.visible BEGIN INSERT INTO pin_change SELECT 1 WHERE NOT EXISTS(SELECT 1 FROM pin_change); END;
                CREATE TEMP TRIGGER covered_insert AFTER INSERT ON main.nodes
                WHEN new.kind=2 AND new.visible AND new.covered BEGIN INSERT INTO pin_change SELECT 1 WHERE NOT EXISTS(SELECT 1 FROM pin_change); END;
                CREATE TEMP TRIGGER covered_update AFTER UPDATE OF src,op,visible,covered ON main.nodes
                WHEN new.kind=2 AND ((new.visible AND new.covered) != (old.visible AND old.covered)
                    OR (new.visible AND new.covered AND (new.src IS NOT old.src OR new.op IS NOT old.op)))
                BEGIN INSERT INTO pin_change SELECT 1 WHERE NOT EXISTS(SELECT 1 FROM pin_change); END;")?;
            self.watching_pins = true;
        }
        Ok(())
    }
    fn pin_progress(&self, downloaded: u64, stored: u64, failed_files: u64) -> Result<PinProgress> {
        // Remaining bytes are logical missing content bytes. Thumbnail sizes are unknown
        // until fetched; a file awaiting only its thumbnail still counts as remaining.
        Ok(self
            .db
            .prepare_cached("SELECT missing,files FROM totals")?
            .query_row([], |r| {
                let remaining_files = r.get(1)?;
                Ok(PinProgress {
                    downloaded_bytes: downloaded,
                    stored_bytes: stored,
                    failed_files,
                    remaining_files,
                    remaining_bytes: r.get(0)?,
                    done: remaining_files == 0,
                })
            })?)
    }
}
fn missing_chunk(db: &rusqlite::Connection, id: &Id, start: u64) -> Result<Option<u64>> {
    Ok(db
        .prepare_cached(include_str!("missing_chunks.sql"))?
        .query_row(params![id, start], |r| r.get(0))
        .optional()?)
}

fn select_pins(
    db: &rusqlite::Connection,
    folder: Option<Id>,
    foreground: bool,
    after: Id,
    failures: &[Id],
) -> Result<Vec<Id>> {
    const ALL: &str = "SELECT id FROM pin_ready WHERE id>?1 AND id<=?2 ORDER BY id LIMIT ?3";
    const FOREGROUND: &str = "WITH RECURSIVE tree(id) AS (
        SELECT ?4 UNION SELECT n.id FROM nodes n JOIN tree t ON n.parent=t.id WHERE n.visible=1 AND n.kind=1
    ) SELECT id FROM pin_ready WHERE parent IN (SELECT id FROM tree) AND id>?1 AND id<=?2 ORDER BY id LIMIT ?3";
    const BACKGROUND: &str = "WITH RECURSIVE tree(id) AS (
        SELECT ?4 UNION SELECT n.id FROM nodes n JOIN tree t ON n.parent=t.id WHERE n.visible=1 AND n.kind=1
    ) SELECT id FROM pin_ready WHERE parent NOT IN (SELECT id FROM tree) AND id>?1 AND id<=?2 ORDER BY id LIMIT ?3";
    let sql = match folder {
        None if foreground => return Ok(Vec::new()),
        Some(ROOT_ID) if !foreground => return Ok(Vec::new()),
        None | Some(ROOT_ID) => ALL,
        _ if foreground => FOREGROUND,
        _ => BACKGROUND,
    };
    // Range scans avoid a computed sort on every queued row; only known
    // failures can be skipped before collecting this window.
    let mut stmt = db.prepare_cached(sql)?;
    let mut selected = Vec::with_capacity(WINDOW);
    let limit = (WINDOW + failures.len()) as u32;
    for (lo, hi) in [(after, [u8::MAX; 16]), (ROOT_ID, after)] {
        if lo >= hi {
            continue;
        }
        let mut rows = if sql == ALL {
            stmt.query(params![lo, hi, limit])?
        } else {
            stmt.query(params![lo, hi, limit, folder])?
        };
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            if !failures.contains(&id) {
                selected.push(id);
                if selected.len() == WINDOW {
                    return Ok(selected);
                }
            }
        }
    }
    Ok(selected)
}

impl Vault {
    fn download_pin(
        &self,
        request: &Request,
        id: &Id,
        reader: &FileReader,
        fetched: &mut u64,
        limit: u64,
        focus_generation: u64,
    ) -> FetchResult<()> {
        let before = *fetched;
        {
            let first = missing_chunk(&self.resume(request)?.db, id, 0)?;
            if let Some(i) = first {
                // One chunk per file per dispatch window. This bounds focus latency
                // and prevents a huge foreground file monopolizing the pin lane.
                if *fetched >= limit || self.resume(request)?.focus.generation != focus_generation {
                    return Ok(());
                }
                reader.blob(request, Part::Chunk(i), fetched)?;
                if missing_chunk(&self.resume(request)?.db, id, i + 1)?.is_some() {
                    return Ok(());
                }
            }
        }
        let (seq, op, thumb) = {
            let g = self.resume(request)?;
            if g.focus.generation != focus_generation {
                return Ok(());
            }
            let v = reader.snapshot(&g)?;
            (v.seq, v.op, v.file.thumb.clone())
        };
        let checked: bool = self
            .resume(request)?
            .db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM verified WHERE src=? AND op=?)")?
            .query_row(params![seq, op], |r| r.get(0))?;
        if !checked {
            // Complete, possibly assembled across calls or shared with another file. Check
            // the file in its own authenticated context before declaring this pin complete.
            reader.whole(request, io::sink(), fetched, 1)?;
        }
        if let Some(t) = thumb {
            let (local,checked): (bool,bool) = self.resume(request)?.db.prepare_cached("SELECT EXISTS(SELECT 1 FROM local WHERE blob=?), EXISTS(SELECT 1 FROM verified_thumbs WHERE src=? AND op=?)")?.query_row(params![t.blob_id,seq,op],|r|Ok((r.get(0)?,r.get(1)?)))?;
            if (!local && *fetched < limit && *fetched == before) || (local && !checked) {
                reader.blob(request, Part::Thumb, fetched)?;
                self.credit(
                    self.resume(request)?,
                    crate::work::Credit::Thumbnail(seq, op),
                    0,
                    true,
                )?;
            }
        }
        Ok(())
    }
    pub fn set_pinned(&self, id: String, pinned: bool) -> Result<()> {
        let request = self.unlocked()?.request()?;
        self.work(&request,|_|Ok(()),|g,(),stop| {crate::work::check(stop)?;
        let id = parse(&id)?;
        let was = explicit(&g.db, &id)?;
        if pinned || !was {
            kind(&g.db, &id)?;
        }
        if was == pinned {
            return Ok(());
        }
        let tx = g.db.transaction()?;
        tx.execute("UPDATE config SET pin_revision=pin_revision+1", [])?;
        if pinned {
            tx.execute("INSERT INTO pins(id,display) VALUES(?1,coalesce((SELECT display FROM nodes WHERE id=?1),''))", [id])?;
        } else {
            tx.execute("DELETE FROM pins WHERE id=?", [id])?;
        }
        let (visible, covered) = if id == ROOT_ID {
            (true, pinned)
        } else {
            let row = tx
                .query_row("SELECT visible,parent FROM nodes WHERE id=?", [id], |r| {
                    Ok((r.get(0)?, r.get::<_, Id>(1)?))
                })
                .optional()?;
            let Some((visible, parent)) = row else {
                crate::rank::flush(&tx,stop)?;
            tx.commit()?;
                return Ok(());
            };
            let covered = pinned || flags(&tx, &parent)?.1;
            tx.execute(
                "UPDATE nodes SET covered=? WHERE id=?",
                params![covered, id],
            )?;
            (visible, covered)
        };
        cascade(&tx, &id, visible, covered)?;
        if pinned {
            let trash = crate::history::trash_root_id();
            // A nested explicit pin can leave `covered` unchanged. Populate its
            // own logical totals, including files covered before this call.
            tx.execute("WITH RECURSIVE tree(id) AS (VALUES(?1) UNION ALL SELECT n.id FROM nodes n JOIN tree t ON n.parent=t.id WHERE n.visible=1 AND n.id!=?2)
                INSERT INTO pin_member SELECT n.id,?1,n.size,n.local_bytes FROM tree t JOIN nodes n ON n.id=t.id WHERE n.kind=2 AND n.visible=1 AND n.covered=1 ON CONFLICT(file,pin) DO NOTHING",params![id, trash])?;
        }
        crate::rank::flush(&tx,stop)?;
            tx.commit()?;
        Ok(())
        },|_,()|Ok(()))
    }
    pub fn pin_count(&self) -> Result<u64> {
        Ok(self
            .unlocked()?
            .db
            .query_row("SELECT pins FROM totals", [], |r| r.get(0))?)
    }
    pub fn list_pins(&self, offset: u32, limit: u32) -> Result<Vec<PinInfo>> {
        self.query(|db,_| {
        if limit > 1000 {
            return Err(SsyncError::InvalidArgument("pin page exceeds 1000".into()));
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(start) = crate::rank::at(db, offset)? else {
            return Ok(Vec::new());
        };
        let mut pins = db.prepare_cached("SELECT id,files,bytes,full,local FROM pins WHERE visible=1 AND (display,id)>=(SELECT display,id FROM pins WHERE id=?) ORDER BY display,id LIMIT ?")?;
        let mut rows = pins.query(params![start, limit])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let id = r.get(0)?;
            out.push(PinInfo {
                node: crate::browse::node(db,&id)?,
                file_count: r.get(1)?,
                total_bytes: r.get(2)?,
                local_file_count: r.get(3)?,
                local_bytes: r.get(4)?,
            });
        }
        Ok(out)
        })
    }
    /// Whether this pin contains (or is contained by) the active subtree.
    /// This is scheduling priority, not policy admission or completion state.
    pub fn pin_foreground(&self, id: String) -> Result<bool> {
        let g = self.unlocked()?;
        let id = parse(&id)?;
        kind(&g.db, &id)?;
        Ok(crate::focus::foreground(&g.db, id, g.focus.folder)?
            || g.focus
                .folder
                .map(|folder| crate::focus::foreground(&g.db, folder, Some(id)))
                .transpose()?
                .unwrap_or(false))
    }

    pub fn pin_download_step(&self, max_bytes: u64) -> Result<PinProgress> {
        let (base, lane) = {
            let g = self.unlocked()?;
            (g.request()?, g.focus.pin_lane.clone())
        };
        let _lane = lane.try_lock().map_err(|_| SsyncError::Cancelled)?;
        enum Step {
            Settled(PinProgress),
            Fetch(u64),
        }
        let step = self.work(
            &base,
            |_| Ok(()),
            |disk, (), stop| {
                disk.reconcile_local(&self.blob_reads, stop)?;
                let progress = disk.pin_progress(0, 0, 0)?;
                if progress.done {
                    return Ok(Step::Settled(progress));
                }
                // Only a call about to fetch needs a revision and change triggers.
                disk.watch_pins()?;
                Ok(Step::Fetch(disk.pin_revision()?))
            },
            |_, step| Ok(step),
        )?;
        let mut request = base.clone();
        request.scope = match step {
            Step::Settled(progress) => return Ok(progress),
            Step::Fetch(rev) => crate::RequestScope::PinWork(rev),
        };
        let mut fetched = 0;
        let mut failed = 0;
        let result = self.collect_pins(&request, max_bytes, &mut fetched, &mut failed);
        let stored = request.stored.load(std::sync::atomic::Ordering::Relaxed);
        if stored > 0 {
            let _ = self.work(
                &base,
                |_| Ok(()),
                |disk, (), _| disk.flush_settled_shards(),
                |_, ()| Ok(()),
            );
        }
        let g = self.resume(&request)?;
        result?;
        g.pin_progress(fetched, stored, failed)
    }
    fn collect_pins(
        &self,
        request: &Request,
        max_bytes: u64,
        fetched: &mut u64,
        failed: &mut u64,
    ) -> Result<()> {
        // Bound failure bookkeeping as well as dispatch memory. After 256 failures
        // return partial progress; the next call continues from the tier cursor.
        let mut failures: Vec<Id> = Vec::new();
        while *fetched < max_bytes && failures.len() < FAILURE_LIMIT {
            let (ids, generation, foreground) = {
                let g = self.resume(request)?;
                let mut selected = Vec::new();
                let mut tier = false;
                let order = if g.focus.pin_fair.background_due() {
                    [false, true]
                } else {
                    [true, false]
                };
                for fg in order {
                    selected = select_pins(
                        &g.db,
                        g.focus.folder,
                        fg,
                        g.focus.pin_after[usize::from(fg)],
                        &failures,
                    )?;
                    if !selected.is_empty() {
                        tier = fg;
                        break;
                    }
                }
                (selected, g.focus.generation, tier)
            };
            if ids.is_empty() {
                break;
            }
            // Tiny budgets retain the single-unit contract (at most one blob overshoot).
            let width = if max_bytes.saturating_sub(*fetched) < WINDOW_BYTES {
                1
            } else {
                FAILURE_LIMIT - failures.len()
            };
            let ids = &ids[..ids.len().min(width)];
            let readers = ids
                .iter()
                .map(|id| self.reader(request, id))
                .collect::<Result<Vec<_>>>()?;
            let mut parts = Vec::new();
            for (id, reader) in ids.iter().zip(&readers) {
                let g = self.resume(request)?;
                if let Some(i) = missing_chunk(&g.db, id, 0)? {
                    parts.push((reader, Part::Chunk(i), request));
                } else if reader.snapshot(&g)?.file.thumb.is_some() {
                    parts.push((reader, Part::Thumb, request));
                }
            }
            if self.resume(request)?.focus.generation != generation {
                continue;
            }
            let completed = self.prefetch_parts(
                request,
                &parts,
                fetched,
                Batch {
                    width: WINDOW,
                    max_bytes: WINDOW_BYTES,
                    thumb_unit: crate::focus::THUMB_STORED,
                },
            )?;
            for (id, reader) in ids.iter().zip(&readers) {
                // Prefetched blobs already landed. Finish verification even if the
                // byte budget is exhausted, but never fetch another missing chunk.
                let prefetched_chunk = parts.iter().any(|(r, part, _)| {
                    std::ptr::eq(*r, reader)
                        && matches!(part, Part::Chunk(_))
                        && completed.contains(id)
                });
                let limit = if prefetched_chunk {
                    *fetched
                } else {
                    max_bytes
                };
                match self.download_pin(request, id, reader, fetched, limit, generation) {
                    Ok(()) => (),
                    Err(FetchError::File(_)) => {
                        *failed += 1;
                        failures.push(*id);
                    }
                    Err(FetchError::Call(e)) => return Err(e),
                }
                let mut g = self.resume(request)?;
                g.focus.pin_after[usize::from(foreground)] = *id;
                if g.focus.generation != generation {
                    break;
                }
            }
            self.resume(request)?.focus.pin_fair.served(foreground);
        }
        Ok(())
    }
    fn read_storage_totals(
        db: &rusqlite::Connection,
        index_path: &std::path::Path,
    ) -> Result<StorageStats> {
        let sql = "SELECT pinned,content,thumbs FROM totals";
        let (pinned_bytes, content_bytes, thumb_bytes): (u64, u64, u64) =
            db.prepare_cached(sql)?
                .query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let cache_bytes = content_bytes
            .checked_sub(pinned_bytes)
            .ok_or_else(|| crate::index::corrupt("invalid storage totals"))?;
        let mut index_bytes = crate::leaf(index_path)?
            .ok_or_else(|| crate::index::corrupt("missing store.db"))?
            .len();
        for suffix in ["-wal", "-shm"] {
            let mut path = index_path.as_os_str().to_os_string();
            path.push(suffix);
            if let Some(m) = crate::leaf(path.as_ref())? {
                index_bytes += m.len();
            }
        }
        Ok(StorageStats {
            pinned_bytes,
            cache_bytes,
            thumb_bytes,
            index_bytes,
        })
    }
    /// O(1) read of the durable catalog storage totals without walking cache shards.
    pub fn cached_storage_stats(&self) -> Result<StorageStats> {
        let index_path = self.unlocked()?.0.data.join(crate::STORE);
        self.point_query(|db, _| Self::read_storage_totals(db, &index_path))
    }
    pub fn storage_stats(&self) -> Result<StorageStats> {
        let request = self.unlocked()?.request()?;
        self.work(
            &request,
            |_| Ok(()),
            |disk, (), stop| disk.reconcile_local(&self.blob_reads, stop),
            |_, _| Ok(()),
        )?;
        let g = self.resume(&request)?;
        Self::read_storage_totals(&g.db, &g.index_path)
    }
    pub fn clear_cache(&self) -> Result<u64> {
        self.evict_cache(u64::MAX)
    }
    pub fn evict_cache(&self, bytes_to_free: u64) -> Result<u64> {
        let request = self.unlocked()?.request()?;
        // Unread restores share the oldest stamp (0). Include the blob id in
        // the continuation key so a page boundary can't skip any of them.
        const CANDIDATES: &str = "SELECT blob,used FROM local
            WHERE (used,blob)>(?,?) AND thumb=? AND protected=0 ORDER BY used,blob LIMIT 128";
        self.work(
            &request,
            |_| Ok(()),
            |g, (), stop| {
                let mut freed = g.reconcile_local(&self.blob_reads, stop)?;
                for thumb in [false, true] {
                    let mut after = (-1i64, [0u8; 32]);
                    while freed < bytes_to_free {
                        crate::work::check(stop)?;
                        if after.0 >= 0 {
                            self.maintain_wal(g, crate::work::Job::Mutation, stop)?;
                        }
                        let ids =
                            g.db.prepare_cached(CANDIDATES)?
                                .query_map(params![after.0, after.1, thumb], |r| {
                                    Ok((r.get::<_, Hash>(0)?, r.get::<_, i64>(1)?))
                                })?
                                .collect::<rusqlite::Result<Vec<_>>>()?;
                        if ids.is_empty() {
                            break;
                        }
                        for (id, used) in ids {
                            after = (used, id);
                            freed += g.unlink(&id, &self.blob_reads, Removal::Evict)?;
                            if freed >= bytes_to_free {
                                break;
                            }
                        }
                    }
                }
                g.flush_settled_shards()?;
                Ok(freed)
            },
            |_, freed| Ok(freed),
        )
    }
}
