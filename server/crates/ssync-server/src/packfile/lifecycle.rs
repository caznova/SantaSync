//! Managed pack lifecycle: eligibility ledger, dead-byte accounting and the
//! internal reclaim of superseded damage.
//!
//! Two different things are called "dead bytes" and this module keeps them
//! apart on purpose.
//!
//! **Internal reclaim (implemented here).** A committed record that the
//! server itself durably recorded as damaged (`damaged` ledger) and that a
//! later verified record for the same id has superseded is the server's own
//! bad copy. It is the packed equivalent of the loose `<id>.bad` file that
//! the frozen contract removes once a `PUT` has stored and verified the
//! blob. Dropping those bytes changes no blob id, no served byte and no
//! visibility, so it is an internal storage optimization (protocol §12),
//! decided from the pack's own durable state alone: `committed`, `damaged`
//! and the derived locations. A record recorded damaged with no later valid
//! record is the packed `.bad`: it stays exactly where it is until a repair.
//!
//! **Sweep authority (not here).** Which live blobs a client still needs is
//! knowledge only its GC marks carry, and the frozen protocol makes a v1
//! store permanently `409 sweep_disabled`: candidates are "a report, never a
//! deletion list". Nothing in this module reads a GC plan, a mark page, a
//! candidate manifest or any other external retention input, and a segment
//! whose every record is a GC candidate is eligible for nothing.
//!
//! **Policy.** One segment is rewritten when its superseded bytes are more
//! than 30% of its committed bytes (the master plan's threshold, applied to
//! internally authorized dead bytes only) and it holds no unrepaired damage.
//! The rewrite copies every live record verbatim into the next segment
//! number, verifies the copy by reading it back, and publishes one committed
//! boundary in which the old row is `0` (retired) and the new row carries
//! the copied bytes. Data precedes the boundary; the ledger, the derived
//! index and the removal of the retired file follow it, and each is
//! something startup or the next fence completes if the process dies in
//! between. Readers hold a pinned descriptor of the old inode, so an old
//! reader finishes with its original bytes while new readers are served
//! from the new segment.
//!
//! **Reservation.** The copy runs beside unfenced uploads: a request that
//! lands meanwhile rotates into the next number, and a crash between the
//! first copied byte and the boundary used to leave two uncommitted segment
//! files above one committed row with nothing on disk to say which was the
//! copy and which the live tail, which a start must refuse ("ambiguous
//! uncommitted pack segment"). So the reclaim first publishes a reservation
//! row for its target number, `0` committed bytes, before it creates the
//! file. A start then names everything above the last live row: a file on the
//! reserved number is the copy (cut to nothing, removed), the highest file is
//! the live tail (cut to its row, removed), and any other is still refused.
//! The row is the retired row the switch later overwrites, so a copy that
//! fails or a process that dies leaves a gapless boundary either way.
use super::*;
use std::os::unix::fs::FileExt;

use crate::directory::Directory;

/// A committed row `<segment> 0` is a retired segment: a reclaim reserved
/// the number, copied every live record into it, and published both rows in
/// one boundary. The row keeps the numbering gapless. The segment file, if a
/// crash left it behind (the copy, or the retired file), holds nothing
/// authoritative: startup cuts it to its empty boundary and removes it, and
/// no scanner opens it.
pub(super) fn retired(committed: &BTreeMap<u32, u64>, segment: u32) -> bool {
    committed.get(&segment) == Some(&0)
}

/// Share of a segment's committed bytes that must be superseded damage
/// before the policy rewrites it: strictly more than `3/10`.
const DEAD_SHARE: (u64, u64) = (3, 10);

/// Standing of one committed record, from the pack's own durable state.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Standing {
    /// Indexed and served from this record.
    Live,
    /// Recorded damaged, never served, and superseded by a later verified
    /// record for the same id. Internally reclaimable.
    Superseded,
    /// Recorded damaged with no verified record for the id: the packed `.bad`.
    /// Kept in place until a repair; a verify/scrub finding.
    Unrepaired,
}

/// The standing of the record at a ledger position, decided by whether a
/// verified record for its id exists.
#[cfg(test)]
pub(super) fn standing(state: &State, segment: u32, payload_offset: u64) -> Standing {
    match state.damaged.get(&(segment, payload_offset)) {
        Some(&(_, id)) if state.locations.contains_key(&id) => Standing::Superseded,
        Some(_) => Standing::Unrepaired,
        None => Standing::Live,
    }
}

/// Per-segment dead-byte accounting, computed without I/O.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SegmentAccount {
    pub segment: u32,
    /// The committed boundary of the segment.
    pub committed_bytes: u64,
    /// Committed bytes of live records.
    pub live_bytes: u64,
    pub superseded_records: u64,
    /// Committed bytes (framing included) of superseded records.
    pub superseded_bytes: u64,
    pub unrepaired_records: u64,
}

impl SegmentAccount {
    /// Authority to rewrite: at least one superseded record and no record
    /// waiting for repair, because a damaged record cannot be moved.
    pub(crate) fn reclaimable(&self) -> bool {
        self.unrepaired_records == 0 && self.superseded_records != 0
    }

    /// The policy: authority, and more than 30% of the committed bytes
    /// superseded. Counted over internally authorized dead bytes only.
    pub(crate) fn eligible(&self) -> bool {
        self.reclaimable()
            && self.superseded_bytes.saturating_mul(DEAD_SHARE.1)
                > self.committed_bytes.saturating_mul(DEAD_SHARE.0)
    }
}

/// The eligibility ledger of every non-retired segment, ascending.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Survey {
    pub segments: Vec<SegmentAccount>,
}

impl Survey {
    pub(crate) fn account(&self, segment: u32) -> Option<SegmentAccount> {
        self.segments
            .binary_search_by_key(&segment, |a| a.segment)
            .ok()
            .map(|i| self.segments[i])
    }

    /// Segments the policy rewrites, ascending; one per fence.
    pub(crate) fn eligible(&self) -> Vec<u32> {
        self.segments
            .iter()
            .filter(|a| a.eligible())
            .map(|a| a.segment)
            .collect()
    }
}

/// Classify every committed record from `committed`, `damaged` and the
/// locations. No I/O, and no input beyond the pack's own durable state.
pub(super) fn survey(state: &State) -> Survey {
    let mut segments: Vec<SegmentAccount> = state
        .committed
        .iter()
        .filter(|(_, boundary)| **boundary != 0)
        .map(|(&segment, &committed_bytes)| SegmentAccount {
            segment,
            committed_bytes,
            live_bytes: committed_bytes,
            ..Default::default()
        })
        .collect();
    for (&(segment, _), &(length, id)) in &state.damaged {
        // A row of a retired segment is stale and names nothing.
        let Ok(i) = segments.binary_search_by_key(&segment, |a| a.segment) else {
            continue;
        };
        let extent = HEADER as u64 + length + TRAILER as u64;
        let account = &mut segments[i];
        account.live_bytes -= extent;
        if state.locations.contains_key(&id) {
            account.superseded_records += 1;
            account.superseded_bytes += extent;
        } else {
            account.unrepaired_records += 1;
        }
    }
    Survey { segments }
}

/// Outcome of one internal reclaim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Reclaim {
    /// The segment whose committed row is now `0`.
    pub retired: u32,
    /// The segment that now holds every live record of `retired`, and is
    /// the active segment.
    pub created: u32,
    pub records: u64,
    pub live_bytes: u64,
    pub superseded_bytes: u64,
    /// False when the retired file could not be unlinked; it holds nothing
    /// authoritative and the next start removes it.
    pub retired_file_removed: bool,
}

/// What the copy wrote, in pack order: the plan the read-back is held to.
struct CopyPlan {
    segment: u32,
    records: Vec<Relocation>,
    end: u64,
    superseded_bytes: u64,
}

/// One live record of a rewritten segment: where the copy found it and where
/// it put it. The move applies only while the id is still indexed at `from`.
struct Relocation {
    id: Id,
    from: Location,
    to: Location,
}

fn corrupt(at: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("corrupt committed pack record at {at}"),
    )
}

impl PackStore {
    /// Policy entry point, for a caller that holds no gate: after a
    /// successful fence, rewrite at most one eligible segment. `Ok(None)`
    /// when nothing is eligible, a reclaim is already in progress, the store
    /// is poisoned, or the disk cannot hold the rewrite. Pending appends
    /// are fenced under the same gate used to choose and seal the source.
    pub(crate) fn reclaim(&self, dir: &Directory) -> io::Result<Option<Reclaim>> {
        {
            let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            if state.poisoned || state.damaged.is_empty() || state.reclaiming.is_some() {
                return Ok(None);
            }
        }
        let gate = self.append_gate.lock().map_err(|_| io::ErrorKind::Other)?;
        self.fence_locked()?;
        let eligible = {
            let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            if state.reclaiming.is_some() {
                return Ok(None);
            }
            survey(&state).eligible()
        };
        let Some(segment) = eligible.first().copied() else {
            return Ok(None);
        };
        match self.start_reclaim(dir, segment, gate) {
            Err(e) if e.kind() == io::ErrorKind::StorageFull => Ok(None),
            other => other.map(Some),
        }
    }

    /// Rewrite one segment whose damaged records were all superseded by later
    /// verified records, dropping exactly those superseded bytes.
    ///
    /// The append gate is held only across the survey and again from the
    /// boundary on. The copy, by far the longest step, runs without it: new
    /// records keep landing in the active segment (rotation skips the
    /// number the copy holds) and readers never wait; a fence runs first if
    /// anything landed, so the boundary below still publishes a fully
    /// committed generation. The state mutex is released across every sync.
    ///
    /// Order of the durable steps, each published only after the previous:
    /// copy and sync the new segment, read it back, publish the boundary
    /// (`old 0`, `new end`), apply it in memory, republish the ledger without
    /// the retired rows, rewrite the derived index, unlink the retired file.
    /// Before the boundary a failure removes the new segment and leaves the
    /// store byte for byte as it was; after it the boundary is authority and
    /// every remaining step is completed by startup or the next fence.
    #[cfg(test)]
    pub(crate) fn reclaim_segment(&self, dir: &Directory, segment: u32) -> io::Result<Reclaim> {
        let gate = self.append_gate.lock().map_err(|_| io::ErrorKind::Other)?;
        self.start_reclaim(dir, segment, gate)
    }

    fn start_reclaim(
        &self,
        dir: &Directory,
        segment: u32,
        gate: std::sync::MutexGuard<'_, ()>,
    ) -> io::Result<Reclaim> {
        let (account, target, counts) = {
            let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            self.validate_write_namespace(&state)?;
            if state.poisoned {
                return Err(io::ErrorKind::Other.into());
            }
            if state.reclaiming.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a pack reclaim is already in progress",
                ));
            }
            if state.dirty {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "pack reclaim requires a fenced store",
                ));
            }
            let account = survey(&state).account(segment).ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "no such committed segment")
            })?;
            if !account.reclaimable() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    if account.unrepaired_records != 0 {
                        "segment holds damage waiting for repair"
                    } else {
                        "segment holds no superseded damage"
                    },
                ));
            }
            // A rotation whose first append failed or was rolled back leaves
            // an empty segment file with no boundary row. The target below is
            // numbered past the last file, so reserving beside that file would
            // publish a row gap that no start accepts. Fenced, such a file
            // holds nothing: verify every rowless entry is empty before
            // removing any of them, as a start would, before numbering.
            let rowless: Vec<u32> = state
                .files
                .keys()
                .copied()
                .filter(|number| !state.committed.contains_key(number))
                .collect();
            for &number in &rowless {
                if state.ends.contains_key(&number) || state.files[&number].metadata()?.len() != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "uncommitted pack segment holds bytes; refusing reclaim",
                    ));
                }
            }
            for number in rowless {
                let file = state.files[&number].try_clone()?;
                if let Err(error) = self.namespace.remove_segment(&segment_name(number), &file) {
                    state.poisoned = true;
                    return Err(error);
                }
                state.files.remove(&number);
            }
            // The next free number; until the boundary `reclaiming` keeps
            // rotation off it, and the active (if this is it) moves past it.
            let target = state
                .files
                .keys()
                .next_back()
                .and_then(|last| last.checked_add(1))
                .ok_or(io::ErrorKind::FileTooLarge)?;
            // Refuse before publishing a reservation row if an untracked file
            // already occupies the target name on disk.
            self.namespace.check_named(&segment_name(target), None)?;
            let counts = (
                state.locations.len() as u64 + state.damaged.len() as u64,
                state.files.len() as u64 + 1,
            );
            (account, target, counts)
        };
        // Room for the rewritten live bytes, one new inode and the metadata
        // replacements, under the same floor as an upload.
        let _room = dir
            .bodies
            .reserve_reclaim(account.live_bytes, counts, &dir.root)?;
        // 1. The fresh segment, registered at once so a scrub capture taken
        //    meanwhile sees a consistent generation, and reserved so neither
        //    a second reclaim nor a rotation lands on its number.
        reclaim_point("surveyed")?;
        let active = target.checked_add(1).ok_or(io::ErrorKind::FileTooLarge)?;
        // 1. Reserve the number in the committed boundary, durably, before a
        //    byte of it exists. From here a start names every segment file
        //    above the last live row: the one on the reserved number is this
        //    copy's, whatever sits above it is the live tail, anything else is
        //    still refused. The row is the one the switch overwrites.
        self.reserve(target, active)?;
        reclaim_point("reserved")?;
        // 2. The fresh segment, registered at once so a scrub capture taken
        //    meanwhile sees a consistent generation; its number is reserved,
        //    so neither a second reclaim nor a rotation lands on it, and the
        //    active has moved past it, so appends during the copy never land
        //    in a segment this rewrite retires or fills.
        let (source, boundary, damaged) = {
            let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            let source = state.files[&segment].try_clone()?;
            let created = self.namespace.create_segment(&segment_name(target))?;
            state.files.insert(target, created);
            state.reclaiming = Some(target);
            (source, state.committed[&segment], state.damaged.clone())
        };
        drop(gate);
        let outcome = self.rewrite_segment(segment, target, &source, boundary, &damaged);
        if let Ok(mut state) = self.state.lock()
            && state.reclaiming == Some(target)
        {
            state.reclaiming = None;
        }
        outcome
    }

    /// Step 1 of a reclaim: publish `target`'s reservation row (`0` committed
    /// bytes) and apply it, moving the active segment to `active` past it so
    /// no upload ever lands on the reserved number. The caller holds the
    /// append gate over a fenced store, so the boundary is published alone.
    /// A file on the reserved number, when the process dies before the
    /// switch, is the copy: a start cuts it to nothing and removes it.
    fn reserve(&self, target: u32, active: u32) -> io::Result<()> {
        let (committed, mut committed_file) = {
            let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            let mut committed = state.committed.clone();
            committed.insert(target, 0);
            (
                committed,
                state
                    .committed_file
                    .as_ref()
                    .map(File::try_clone)
                    .transpose()?,
            )
        };
        if let Err(e) = self.write_committed_locked(&committed, &mut committed_file) {
            // Publication can fail after rename: never go on with a boundary
            // on disk that memory does not describe.
            self.state
                .lock()
                .map_err(|_| io::ErrorKind::Other)?
                .poisoned = true;
            return Err(e);
        }
        let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        state.committed = committed;
        state.committed_file = committed_file;
        state.ends.insert(target, 0);
        state.active = active;
        state.end = 0;
        Ok(())
    }

    /// Steps 2 to 7 of a reclaim whose fresh `target` segment exists and is
    /// registered. Before the boundary every failure discards `target`.
    fn rewrite_segment(
        &self,
        segment: u32,
        target: u32,
        source: &File,
        boundary: u64,
        damaged: &Damaged,
    ) -> io::Result<Reclaim> {
        reclaim_point("created")?;
        // 2. Copy the live records verbatim, verifying each source record as
        //    it streams and the whole target after its sync. No gate: uploads,
        //    marks and fences proceed into the active segment meanwhile.
        let plan = match self.copy_segment(source, boundary, segment, damaged, target) {
            Ok(plan) => plan,
            Err(e) => return Err(self.abandon(target, e)),
        };
        // 3. The boundary: the point of no return. Until it is published the
        //    new segment is a reserved segment with nothing committed, a start
        //    cuts to zero. From here on the append gate excludes every append,
        //    mark and fence.
        let _gate = self.append_gate.lock().map_err(|_| io::ErrorKind::Other)?;
        {
            let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            let refused = if state.poisoned {
                Some(io::ErrorKind::Other.into())
            } else {
                self.validate_write_namespace(&state).err()
            };
            let dirty = state.dirty;
            drop(state);
            if let Some(e) = refused {
                return Err(self.abandon(target, e));
            }
            if dirty {
                // Whatever landed beside the copy is committed first, so
                // the boundary and the index below publish a generation in
                // which every indexed record is committed.
                if let Err(e) = self.fence_locked() {
                    return Err(self.abandon(target, e));
                }
            }
        }
        let (mut committed, mut committed_file) = {
            let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            // The boundary switch must be sufficient on its own, even if the
            // process stops before publishing the pruned damage ledger.
            // Never relocate a changed record or retire newly unrepaired damage.
            if state.committed.get(&segment) != Some(&boundary)
                || !survey(&state)
                    .account(segment)
                    .is_some_and(|a| a.reclaimable())
                || plan
                    .records
                    .iter()
                    .any(|r| state.locations.get(&r.id) != Some(&r.from))
            {
                drop(state);
                return Err(self.abandon(
                    target,
                    io::Error::new(io::ErrorKind::WouldBlock, "source changed during reclaim"),
                ));
            }
            (
                state.committed.clone(),
                state
                    .committed_file
                    .as_ref()
                    .map(File::try_clone)
                    .transpose()?,
            )
        };
        committed.insert(segment, 0);
        committed.insert(target, plan.end);
        if let Err(e) = self.write_committed_locked(&committed, &mut committed_file) {
            // Publication can fail after rename: never unlink either generation.
            self.state
                .lock()
                .map_err(|_| io::ErrorKind::Other)?
                .poisoned = true;
            return Err(e);
        }
        reclaim_point("switched")?;
        // 4. The boundary is authority: apply it.
        {
            let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            state.committed = committed;
            state.committed_file = committed_file;
            for rel in &plan.records {
                state.locations.insert(rel.id, rel.to);
            }
            state.ends.insert(segment, 0);
            state.ends.insert(target, plan.end);
            // The active moved past `target` for the copy; when nothing landed
            // there, `target` is the active segment again, the highest one,
            // exactly as after any rewrite.
            let past = target.saturating_add(1);
            if state.active == past && !state.files.contains_key(&past) {
                state.active = target;
                state.end = plan.end;
            }
            state.damaged.retain(|(s, _), _| *s != segment);
            // Rows of the relocated records point at the retired segment
            // until the index is rebuilt from authority.
            state.index_rebuild = true;
        }
        // 5. The ledger without the retired rows. A stale row on disk is
        //    tolerated by every reader once its segment is retired.
        let (ledger, mut damaged_file) = {
            let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            (
                state.damaged.clone(),
                state
                    .damaged_file
                    .as_ref()
                    .map(File::try_clone)
                    .transpose()?,
            )
        };
        let bytes = damaged_bytes(&ledger);
        match self
            .namespace
            .publish(c"damaged", &mut damaged_file, &bytes)
        {
            Ok(()) => {
                let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                state.damaged_file = damaged_file;
                state.damaged_len = bytes.len() as u64;
                state.damaged_rebuild = false;
            }
            Err(e) => {
                // A failed read-back or sync may follow the rename. Let startup
                // pin whichever ledger survived; both describe this boundary.
                self.state
                    .lock()
                    .map_err(|_| io::ErrorKind::Other)?
                    .poisoned = true;
                return Err(e);
            }
        }
        reclaim_point("ledger")?;
        // 6. The derived index from authority. On failure the next fence
        //    rewrites it (`index_rebuild` stays set).
        let (mut rows, mut index_file) = {
            let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            let rows: Vec<(Location, Id)> = state
                .locations
                .iter()
                .map(|(id, loc)| (*loc, *id))
                .collect();
            let index_file = state.index_file.as_ref().map(File::try_clone).transpose()?;
            (rows, index_file)
        };
        match self.rewrite_index(&mut rows, &mut index_file) {
            Ok(len) => {
                let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                state.index_len = len;
                state.index_blocks = (rows.len() as u64).div_ceil(index::BLOCK_ROWS as u64);
                state.index_rebuild = false;
                state.index_file = index_file;
            }
            Err(e) => {
                diagnostic!(
                    "pack reclaim: index not rewritten ({}); the next fence rewrites it",
                    e.kind()
                );
            }
        }
        reclaim_point("indexed")?;
        // 7. Retire the file. Readers keep their pinned inode.
        let removed = {
            let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            let file = state.files[&segment].try_clone();
            match file.and_then(|file| self.namespace.remove_segment(&segment_name(segment), &file))
            {
                Ok(()) => {
                    state.files.remove(&segment);
                    // `ends` keeps the retired row at 0: the next fence
                    // publishes `ends` as the boundary, gapless.
                    true
                }
                Err(e) => {
                    diagnostic!(
                        "pack reclaim: retired segment {segment} not removed ({}); the next start removes it",
                        e.kind()
                    );
                    false
                }
            }
        };
        Ok(Reclaim {
            retired: segment,
            created: target,
            records: plan.records.len() as u64,
            live_bytes: plan.end,
            superseded_bytes: plan.superseded_bytes,
            retired_file_removed: removed,
        })
    }

    /// Stream every live record of `segment`'s committed prefix into the new
    /// `target`, skipping the ledger extents without reading them. Each
    /// source record is verified while it streams; the target is synced and
    /// then read back whole, record by record, through the same parsing a
    /// start applies, and held to the plan.
    fn copy_segment(
        &self,
        source: &File,
        boundary: u64,
        segment: u32,
        damaged: &Damaged,
        target: u32,
    ) -> io::Result<CopyPlan> {
        let writer =
            self.state.lock().map_err(|_| io::ErrorKind::Other)?.files[&target].try_clone()?;
        let mut plan = CopyPlan {
            segment: target,
            records: Vec::new(),
            end: 0,
            superseded_bytes: 0,
        };
        let mut rest = vec![0u8; MICRO_BLOB as usize + TRAILER];
        let mut offset = 0u64;
        let mut out = 0u64;
        while offset < boundary {
            if let Some(&(length, _)) = damaged.get(&(segment, offset + HEADER as u64)) {
                let (start, len) = damaged_record(offset + HEADER as u64, length);
                debug_assert_eq!(start, offset);
                plan.superseded_bytes += len;
                offset += len;
                continue;
            }
            let mut header = [0u8; HEADER];
            source.read_exact_at(&mut header, offset)?;
            if &header[..4] != MAGIC {
                return Err(corrupt(format!("{segment}:{offset}")));
            }
            let id: Id = header[4..36].try_into().unwrap();
            let len = u32::from_be_bytes(header[36..40].try_into().unwrap()) as u64;
            let record_len = HEADER as u64 + len + TRAILER as u64;
            if !(1..MICRO_BLOB).contains(&len)
                || offset
                    .checked_add(record_len)
                    .is_none_or(|end| end > boundary)
            {
                return Err(corrupt(format!("{segment}:{offset}")));
            }
            source.read_exact_at(&mut rest[..len as usize + TRAILER], offset + HEADER as u64)?;
            let mut record_hash = blake3::Hasher::new();
            record_hash.update(&header);
            record_hash.update(&rest[..len as usize]);
            if record_hash.finalize().as_bytes() != &rest[len as usize..len as usize + TRAILER]
                || blake3::hash(&rest[..len as usize]).as_bytes() != &id
            {
                return Err(corrupt(format!("{segment}:{offset}")));
            }
            writer.write_all_at(&header, out)?;
            reclaim_point("payload")?;
            writer.write_all_at(&rest[..len as usize + TRAILER], out + HEADER as u64)?;
            plan.records.push(Relocation {
                id,
                from: Location {
                    segment,
                    offset: offset + HEADER as u64,
                    length: len,
                },
                to: Location {
                    segment: target,
                    offset: out + HEADER as u64,
                    length: len,
                },
            });
            out += record_len;
            offset += record_len;
            reclaim_point("record")?;
        }
        if offset != boundary {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "committed pack boundary is not a record boundary",
            ));
        }
        plan.end = out;
        writer.sync_all()?;
        verify_copied(&writer, &plan)?;
        reclaim_point("copied")?;
        Ok(plan)
    }

    /// Remove the fresh segment of a reclaim that failed before its boundary
    /// was published. A simulated crash leaves it for the start rules.
    fn abandon(&self, target: u32, error: io::Error) -> io::Error {
        if is_crash(&error) {
            return error;
        }
        match self.discard_segment(target) {
            Ok(()) => error,
            Err(cleanup) => cleanup,
        }
    }

    /// Unlink the reserved segment of a reclaim that failed before its
    /// boundary was published. Poisons the store when the namespace cannot be
    /// made consistent again. Its reservation row stays at zero: it was
    /// published before the file existed and keeps the rows gapless.
    fn discard_segment(&self, number: u32) -> io::Result<()> {
        let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        let Some(file) = state.files.remove(&number) else {
            return Ok(());
        };
        state.ends.insert(number, 0);
        let removed = self.namespace.remove_segment(&segment_name(number), &file);
        if removed.is_err() {
            state.poisoned = true;
        }
        removed
    }

    /// Physically reclaim a verified GC candidate set from committed pack
    /// segments. Rewrites every non-retired segment holding at least one ID in
    /// `candidates` using the same crash-safe reservation + boundary switch as
    /// internal reclaim, dropping those candidate records and unlinking the
    /// retired segment files. Returns `(reclaimed_ids, reclaimed_payload_bytes)`.
    pub(crate) fn sweep_reclaim_candidates(
        &self,
        dir: &Directory,
        candidates: &std::collections::BTreeSet<Id>,
    ) -> io::Result<(Vec<(Id, u64)>, u64)> {
        if candidates.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let segments_to_rewrite: Vec<u32> = {
            let _gate = self.append_gate.lock().map_err(|_| io::ErrorKind::Other)?;
            self.fence_locked()?;
            let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            if state.poisoned || state.reclaiming.is_some() {
                return Err(io::Error::other("pack store busy or poisoned during sweep"));
            }
            let mut segs = std::collections::BTreeSet::new();
            for id in candidates {
                if let Some(loc) = state.locations.get(id) {
                    segs.insert(loc.segment);
                }
            }
            segs.into_iter().collect()
        };
        let mut removed_items = Vec::new();
        let mut reclaimed_frame_bytes = 0u64;
        for segment in segments_to_rewrite {
            let (items, frames) = self.sweep_rewrite_one_segment(dir, segment, candidates)?;
            removed_items.extend(items);
            reclaimed_frame_bytes += frames;
        }
        Ok((removed_items, reclaimed_frame_bytes))
    }

    fn sweep_rewrite_one_segment(
        &self,
        dir: &Directory,
        segment: u32,
        candidates: &std::collections::BTreeSet<Id>,
    ) -> io::Result<(Vec<(Id, u64)>, u64)> {
        let gate = self.append_gate.lock().map_err(|_| io::ErrorKind::Other)?;
        self.fence_locked()?;
        let (target, live_estimate, counts) = {
            let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            self.validate_write_namespace(&state)?;
            if state.poisoned || state.reclaiming.is_some() || state.dirty {
                return Err(io::Error::other("pack store not ready for sweep rewrite"));
            }
            let Some(account) = survey(&state).account(segment) else {
                return Ok((Vec::new(), 0));
            };
            if account.unrepaired_records != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "segment holds damage waiting for repair",
                ));
            }
            let has_candidate = candidates.iter().any(|id| {
                state
                    .locations
                    .get(id)
                    .is_some_and(|l| l.segment == segment)
            });
            if !has_candidate {
                return Ok((Vec::new(), 0));
            }
            let rowless: Vec<u32> = state
                .files
                .keys()
                .copied()
                .filter(|number| !state.committed.contains_key(number))
                .collect();
            for &number in &rowless {
                if state.ends.contains_key(&number) || state.files[&number].metadata()?.len() != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "uncommitted pack segment holds bytes; refusing sweep reclaim",
                    ));
                }
            }
            for number in rowless {
                let file = state.files[&number].try_clone()?;
                if let Err(error) = self.namespace.remove_segment(&segment_name(number), &file) {
                    state.poisoned = true;
                    return Err(error);
                }
                state.files.remove(&number);
            }
            let target = state
                .files
                .keys()
                .next_back()
                .and_then(|last| last.checked_add(1))
                .ok_or(io::ErrorKind::FileTooLarge)?;
            self.namespace.check_named(&segment_name(target), None)?;
            let counts = (
                state.locations.len() as u64 + state.damaged.len() as u64,
                state.files.len() as u64 + 1,
            );
            (target, account.live_bytes, counts)
        };
        let _room = dir
            .bodies
            .reserve_reclaim(live_estimate, counts, &dir.root)?;
        let active = target.checked_add(1).ok_or(io::ErrorKind::FileTooLarge)?;
        self.reserve(target, active)?;
        let (source, boundary, damaged) = {
            let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            let source = state.files[&segment].try_clone()?;
            let created = self.namespace.create_segment(&segment_name(target))?;
            state.files.insert(target, created);
            state.reclaiming = Some(target);
            (source, state.committed[&segment], state.damaged.clone())
        };
        drop(gate);

        let copy_res =
            self.copy_segment_for_sweep(&source, boundary, segment, &damaged, candidates, target);
        let outcome = (|| -> io::Result<(Vec<(Id, u64)>, u64)> {
            let (plan, swept) = match copy_res {
                Ok(v) => v,
                Err(e) => return Err(self.abandon(target, e)),
            };
            let _gate = self.append_gate.lock().map_err(|_| io::ErrorKind::Other)?;
            {
                let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                let refused = if state.poisoned {
                    Some(io::ErrorKind::Other.into())
                } else {
                    self.validate_write_namespace(&state).err()
                };
                let dirty = state.dirty;
                drop(state);
                if let Some(e) = refused {
                    return Err(self.abandon(target, e));
                }
                if dirty && let Err(e) = self.fence_locked() {
                    return Err(self.abandon(target, e));
                }
            }
            let (mut committed, mut committed_file) = {
                let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                if state.committed.get(&segment) != Some(&boundary)
                    || plan
                        .records
                        .iter()
                        .any(|r| state.locations.get(&r.id) != Some(&r.from))
                    || swept
                        .iter()
                        .any(|(id, from_loc)| state.locations.get(id) != Some(from_loc))
                {
                    drop(state);
                    return Err(self.abandon(
                        target,
                        io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "source changed during sweep reclaim",
                        ),
                    ));
                }
                (
                    state.committed.clone(),
                    state
                        .committed_file
                        .as_ref()
                        .map(File::try_clone)
                        .transpose()?,
                )
            };
            committed.insert(segment, 0);
            committed.insert(target, plan.end);
            if let Err(e) = self.write_committed_locked(&committed, &mut committed_file) {
                self.state
                    .lock()
                    .map_err(|_| io::ErrorKind::Other)?
                    .poisoned = true;
                return Err(e);
            }
            let mut removed_items = Vec::with_capacity(swept.len());
            {
                let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                state.committed = committed;
                state.committed_file = committed_file;
                for (id, loc) in &swept {
                    state.locations.remove(id);
                    removed_items.push((*id, loc.length));
                }
                for rel in &plan.records {
                    state.locations.insert(rel.id, rel.to);
                }
                state.ends.insert(segment, 0);
                state.ends.insert(target, plan.end);
                let past = target.saturating_add(1);
                if state.active == past && !state.files.contains_key(&past) {
                    state.active = target;
                    state.end = plan.end;
                }
                state.damaged.retain(|(s, _), _| *s != segment);
                state.index_rebuild = true;
            }
            let has_damage = {
                let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                state.damaged_file.is_some() || !state.damaged.is_empty()
            };
            if has_damage {
                let (ledger, mut damaged_file) = {
                    let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                    (
                        state.damaged.clone(),
                        state
                            .damaged_file
                            .as_ref()
                            .map(File::try_clone)
                            .transpose()?,
                    )
                };
                let bytes = damaged_bytes(&ledger);
                if let Ok(()) = self
                    .namespace
                    .publish(c"damaged", &mut damaged_file, &bytes)
                    && let Ok(mut state) = self.state.lock()
                {
                    state.damaged_file = damaged_file;
                    state.damaged_len = bytes.len() as u64;
                    state.damaged_rebuild = false;
                }
            }
            let (mut rows, mut index_file) = {
                let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                let rows: Vec<(Location, Id)> = state
                    .locations
                    .iter()
                    .map(|(id, loc)| (*loc, *id))
                    .collect();
                let index_file = state.index_file.as_ref().map(File::try_clone).transpose()?;
                (rows, index_file)
            };
            if let Ok(len) = self.rewrite_index(&mut rows, &mut index_file)
                && let Ok(mut state) = self.state.lock()
            {
                state.index_len = len;
                state.index_blocks = (rows.len() as u64).div_ceil(index::BLOCK_ROWS as u64);
                state.index_rebuild = false;
                state.index_file = index_file;
            }
            {
                let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                if let Some(file) = state.files.get(&segment).and_then(|f| f.try_clone().ok())
                    && self
                        .namespace
                        .remove_segment(&segment_name(segment), &file)
                        .is_ok()
                {
                    state.files.remove(&segment);
                }
                // If every record in the segment was swept (`plan.end == 0`),
                // `target` is also retired at 0 bytes and can be unlinked now.
                if plan.end == 0
                    && let Some(file) = state.files.get(&target).and_then(|f| f.try_clone().ok())
                    && self
                        .namespace
                        .remove_segment(&segment_name(target), &file)
                        .is_ok()
                {
                    state.files.remove(&target);
                }
            }
            Ok((removed_items, plan.superseded_bytes))
        })();

        if let Ok(mut state) = self.state.lock()
            && state.reclaiming == Some(target)
        {
            state.reclaiming = None;
        }
        outcome
    }

    fn copy_segment_for_sweep(
        &self,
        source: &File,
        boundary: u64,
        segment: u32,
        damaged: &Damaged,
        candidates: &std::collections::BTreeSet<Id>,
        target: u32,
    ) -> io::Result<(CopyPlan, Vec<(Id, Location)>)> {
        let writer =
            self.state.lock().map_err(|_| io::ErrorKind::Other)?.files[&target].try_clone()?;
        let mut plan = CopyPlan {
            segment: target,
            records: Vec::new(),
            end: 0,
            superseded_bytes: 0,
        };
        let mut swept = Vec::new();
        let mut rest = vec![0u8; MICRO_BLOB as usize + TRAILER];
        let mut offset = 0u64;
        let mut out = 0u64;
        while offset < boundary {
            if let Some(&(length, _)) = damaged.get(&(segment, offset + HEADER as u64)) {
                let (_, len) = damaged_record(offset + HEADER as u64, length);
                plan.superseded_bytes += len;
                offset += len;
                continue;
            }
            let mut header = [0u8; HEADER];
            source.read_exact_at(&mut header, offset)?;
            if &header[..4] != MAGIC {
                return Err(corrupt(format!("{segment}:{offset}")));
            }
            let id: Id = header[4..36].try_into().unwrap();
            let len = u32::from_be_bytes(header[36..40].try_into().unwrap()) as u64;
            let record_len = HEADER as u64 + len + TRAILER as u64;
            if !(1..MICRO_BLOB).contains(&len)
                || offset
                    .checked_add(record_len)
                    .is_none_or(|end| end > boundary)
            {
                return Err(corrupt(format!("{segment}:{offset}")));
            }
            source.read_exact_at(&mut rest[..len as usize + TRAILER], offset + HEADER as u64)?;
            let mut record_hash = blake3::Hasher::new();
            record_hash.update(&header);
            record_hash.update(&rest[..len as usize]);
            if record_hash.finalize().as_bytes() != &rest[len as usize..len as usize + TRAILER]
                || blake3::hash(&rest[..len as usize]).as_bytes() != &id
            {
                return Err(corrupt(format!("{segment}:{offset}")));
            }
            let from = Location {
                segment,
                offset: offset + HEADER as u64,
                length: len,
            };
            if candidates.contains(&id) {
                swept.push((id, from));
                plan.superseded_bytes += record_len;
                offset += record_len;
                continue;
            }
            writer.write_all_at(&header, out)?;
            writer.write_all_at(&rest[..len as usize + TRAILER], out + HEADER as u64)?;
            plan.records.push(Relocation {
                id,
                from,
                to: Location {
                    segment: target,
                    offset: out + HEADER as u64,
                    length: len,
                },
            });
            out += record_len;
            offset += record_len;
        }
        if offset != boundary {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "committed pack boundary is not a record boundary",
            ));
        }
        plan.end = out;
        writer.sync_all()?;
        if plan.end > 0 {
            verify_copied(&writer, &plan)?;
        }
        Ok((plan, swept))
    }
}

/// Read the synced copy back whole and hold it to the plan: the same framing,
/// checksum and id checks a start applies, in the same order and at the same
/// offsets the plan recorded, and nothing beyond.
fn verify_copied(file: &File, plan: &CopyPlan) -> io::Result<()> {
    let mut rest = vec![0u8; MICRO_BLOB as usize + TRAILER];
    let mut offset = 0u64;
    let mut expected = plan.records.iter();
    while offset < plan.end {
        let mut header = [0u8; HEADER];
        file.read_exact_at(&mut header, offset)?;
        if &header[..4] != MAGIC {
            return Err(corrupt(format!("{}:{offset}", plan.segment)));
        }
        let id: Id = header[4..36].try_into().unwrap();
        let len = u32::from_be_bytes(header[36..40].try_into().unwrap()) as u64;
        let record_len = HEADER as u64 + len + TRAILER as u64;
        if !(1..MICRO_BLOB).contains(&len)
            || offset
                .checked_add(record_len)
                .is_none_or(|end| end > plan.end)
        {
            return Err(corrupt(format!("{}:{offset}", plan.segment)));
        }
        file.read_exact_at(&mut rest[..len as usize + TRAILER], offset + HEADER as u64)?;
        let mut record_hash = blake3::Hasher::new();
        record_hash.update(&header);
        record_hash.update(&rest[..len as usize]);
        if record_hash.finalize().as_bytes() != &rest[len as usize..len as usize + TRAILER]
            || blake3::hash(&rest[..len as usize]).as_bytes() != &id
        {
            return Err(corrupt(format!("{}:{offset}", plan.segment)));
        }
        let want = expected
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "copy exceeds its plan"))?;
        if want.id != id
            || want.to.segment != plan.segment
            || want.to.offset != offset + HEADER as u64
            || want.to.length != len
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "copied record differs from its plan",
            ));
        }
        offset += record_len;
    }
    if offset != plan.end || expected.next().is_some() || file.metadata()?.len() != plan.end {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "copied segment differs from its plan",
        ));
    }
    Ok(())
}

// Deterministic cutpoint hook for tests, fired inside a real reclaim at each
// durable step while no state mutex is held. A hook that returns `true`
// simulates the process dying at that point: the reclaim stops without any
// cleanup and reports `SimulatedCrash`, leaving exactly the bytes a crash
// would. Thread-local like the fence hook; compiled out of production builds.
#[cfg(test)]
pub(crate) type ReclaimHook = Box<dyn FnMut(&'static str) -> bool + Send>;

#[cfg(test)]
thread_local! {
    static RECLAIM_HOOK: std::cell::RefCell<Option<ReclaimHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
#[derive(Debug)]
struct SimulatedCrash;

#[cfg(test)]
impl std::fmt::Display for SimulatedCrash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("simulated crash during pack reclaim")
    }
}

#[cfg(test)]
impl std::error::Error for SimulatedCrash {}

#[cfg(test)]
fn is_crash(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<SimulatedCrash>())
}

#[cfg(test)]
pub(super) fn reclaim_point(stage: &'static str) -> io::Result<()> {
    // A copy hook may itself fence an upload. Do not recursively invoke the
    // same hook for that nested committed publication.
    let crash = RECLAIM_HOOK.with(|hook| {
        hook.try_borrow_mut()
            .ok()
            .is_some_and(|mut hook| hook.as_mut().is_some_and(|h| h(stage)))
    });
    if crash {
        return Err(io::Error::other(SimulatedCrash));
    }
    Ok(())
}

#[cfg(not(test))]
fn is_crash(_: &io::Error) -> bool {
    false
}

#[cfg(not(test))]
fn reclaim_point(_: &'static str) -> io::Result<()> {
    Ok(())
}

/// Installs a reclaim cutpoint hook for the current thread; dropped on panic.
#[cfg(test)]
pub(crate) struct ReclaimHookGuard;

#[cfg(test)]
impl Drop for ReclaimHookGuard {
    fn drop(&mut self) {
        RECLAIM_HOOK.with(|hook| *hook.borrow_mut() = None);
    }
}

#[cfg(test)]
pub(crate) fn install_reclaim_hook(hook: ReclaimHook) -> ReclaimHookGuard {
    RECLAIM_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    ReclaimHookGuard
}

#[cfg(test)]
impl PackStore {
    /// The eligibility ledger, under the state lock. No I/O.
    pub(crate) fn survey(&self) -> io::Result<Survey> {
        let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        Ok(survey(&state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directory::Directory;
    use std::{
        fs,
        io::Read,
        os::unix::fs::FileExt,
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    const RECORD: usize = 1000;
    const FRAMED: u64 = HEADER as u64 + RECORD as u64 + TRAILER as u64;
    /// Uploads acknowledged beside a reclaim copy, for the test to find.
    type Landed = Arc<std::sync::Mutex<Vec<(Id, Vec<u8>)>>>;

    struct Seeded {
        root: PathBuf,
        dir: Arc<Directory>,
        store: Arc<PackStore>,
        bytes: Vec<Vec<u8>>,
        ids: Vec<Id>,
        places: Vec<Location>,
    }

    /// `count` records of `RECORD` bytes, each published through its own
    /// fence, all in segment 0.
    fn seeded(root: &std::path::Path, count: usize) -> Seeded {
        // The server's directory (layout, LOCK, capacity ledger) first, then
        // the pack store inside it, exactly as `Server::bind` opens them.
        let dir = Directory::open(root).unwrap().0;
        // The rest of the layout the server has by its first upload
        // (`ensure_write_ready`, `store::start`): the capacity sampler
        // statvfs's each of them before admitting a rewrite.
        fs::create_dir_all(root.join("blobs")).unwrap();
        fs::create_dir_all(root.join("tmp")).unwrap();
        fs::write(root.join("journal"), b"").unwrap();
        let (store, _) = PackStore::open(root).unwrap();
        let mut s = Seeded {
            root: root.to_path_buf(),
            dir,
            store,
            bytes: Vec::new(),
            ids: Vec::new(),
            places: Vec::new(),
        };
        for _ in 0..count {
            let n = s.bytes.len();
            let bytes: Vec<u8> = (0..RECORD).map(|i| (i + n) as u8).collect();
            let (id, loc) = put(&s.store, &bytes);
            s.bytes.push(bytes);
            s.ids.push(id);
            s.places.push(loc);
        }
        s
    }

    fn put(store: &PackStore, bytes: &[u8]) -> (Id, Location) {
        let id = *blake3::hash(bytes).as_bytes();
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(bytes, 0).unwrap();
        let (loc, _) = store.append(id, bytes.len() as u64, stage).unwrap();
        store.sync_pending().unwrap();
        (id, loc)
    }

    /// Corrupt the record's payload on disk and land the damage mark through
    /// the real route: the id is reported absent from now on.
    fn damage(s: &Seeded, k: usize) -> (Id, Vec<u8>, Location) {
        let (id, bytes, loc) = (s.ids[k], s.bytes[k].clone(), s.places[k]);
        let path = s
            .root
            .join("packs")
            .join(segment_name(loc.segment).to_str().unwrap());
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.write_all_at(&[bytes[0] ^ 0xff], loc.offset).unwrap();
        file.sync_all().unwrap();
        assert!(s.store.mark_damaged(&id).unwrap());
        assert!(s.store.location(&id).unwrap().is_none());
        (id, bytes, loc)
    }

    /// Store and verify the same content again: the repair the ledger waits
    /// for, appended after the damage and fenced.
    fn repair(store: &PackStore, id: Id, bytes: &[u8]) -> Location {
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(bytes, 0).unwrap();
        let loc = store
            .append_verified(id, bytes.len() as u64, stage, None, |_| Ok(true))
            .unwrap();
        store.sync_pending().unwrap();
        assert_eq!(store.location(&id).unwrap(), Some(loc));
        loc
    }

    fn damage_and_repair(s: &Seeded, k: usize) -> (Id, Vec<u8>) {
        let (id, bytes, _) = damage(s, k);
        repair(&s.store, id, &bytes);
        (id, bytes)
    }

    fn framed(len: u64) -> u64 {
        HEADER as u64 + len + TRAILER as u64
    }

    fn account(s: &Seeded, segment: u32) -> SegmentAccount {
        s.store.survey().unwrap().account(segment).unwrap()
    }

    fn pack_names(root: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(root.join("packs"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_str().unwrap().to_owned())
            .collect();
        names.sort();
        names
    }

    fn read_record(store: &PackStore, id: &Id) -> Vec<u8> {
        let loc = store.location(id).unwrap().expect("indexed");
        let mut file = store.open_blob(loc).unwrap();
        let mut out = Vec::new();
        file.read_to_end(&mut out).unwrap();
        out
    }

    fn offline_verify(root: &std::path::Path) -> anyhow::Result<()> {
        scan::verify(root, open_directory(root)?, |_| ())
    }

    fn committed(root: &std::path::Path) -> BTreeMap<u32, u64> {
        parse_committed(&fs::read(root.join("packs/committed")).unwrap()).unwrap()
    }

    fn rows(pairs: &[(u32, u64)]) -> BTreeMap<u32, u64> {
        pairs.iter().copied().collect()
    }

    #[test]
    fn survey_classifies_records_from_the_pack_state_alone_and_applies_the_threshold() {
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 10);
        let all = account(&s, 0);
        assert_eq!(
            (
                all.committed_bytes,
                all.live_bytes,
                all.superseded_records,
                all.superseded_bytes,
                all.unrepaired_records
            ),
            (10 * FRAMED, 10 * FRAMED, 0, 0, 0)
        );
        assert!(
            !all.eligible(),
            "a segment without superseded damage is not eligible"
        );

        // Exactly 30% superseded is not more than 30%.
        for k in 0..3 {
            damage_and_repair(&s, k);
        }
        let three = account(&s, 0);
        assert_eq!(
            (
                three.superseded_records,
                three.superseded_bytes,
                three.unrepaired_records
            ),
            (3, 3 * FRAMED, 0)
        );
        assert!(three.reclaimable());
        assert!(!three.eligible(), "exactly 30% dead stays");

        // Damage waiting for repair is never reclaimable.
        let (waiting, bytes, _) = damage(&s, 3);
        let blocked = account(&s, 0);
        assert_eq!(
            (blocked.superseded_records, blocked.unrepaired_records),
            (3, 1)
        );
        // Thirteen records by now: the three repairs are live records too.
        assert_eq!(blocked.committed_bytes, 13 * FRAMED);
        assert_eq!(blocked.live_bytes, 13 * FRAMED - 4 * FRAMED);
        assert!(!blocked.reclaimable());
        assert!(!blocked.eligible());

        // The repair supersedes it: four superseded among fourteen records
        // (ten originals, four repairs) is under the threshold.
        repair(&s.store, waiting, &bytes);
        let four = account(&s, 0);
        assert_eq!((four.superseded_records, four.unrepaired_records), (4, 0));
        assert!(four.reclaimable());
        assert!(!four.eligible(), "4/14 = 28.6%");
        // One more: five among fifteen is more than 30%.
        damage_and_repair(&s, 4);
        let five = account(&s, 0);
        assert_eq!(
            (five.committed_bytes, five.superseded_bytes),
            (15 * FRAMED, 5 * FRAMED)
        );
        assert!(five.eligible());
        assert_eq!(s.store.survey().unwrap().eligible(), [0]);

        // Per-record standing, from the ledger and the locations alone.
        {
            let state = s.store.state.lock().unwrap();
            assert_eq!(
                standing(&state, 0, s.places[0].offset),
                Standing::Superseded
            );
            assert_eq!(standing(&state, 0, s.places[5].offset), Standing::Live);
            assert_eq!(standing(&state, 0, s.places[9].offset), Standing::Live);
            assert_eq!(
                standing(&state, 7, 40),
                Standing::Live,
                "no ledger row is a live standing"
            );
        }
    }

    #[test]
    fn reclaim_rewrites_only_superseded_damage_and_preserves_every_live_byte() {
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        // Segment 0 now holds A B C D A' B': six records, two superseded.
        assert_eq!(account(&s, 0).committed_bytes, 6 * FRAMED);
        let dir = &s.dir;

        let done = s.store.reclaim_segment(dir, 0).unwrap();
        assert_eq!(
            done,
            Reclaim {
                retired: 0,
                created: 1,
                records: 4,
                live_bytes: 4 * FRAMED,
                superseded_bytes: 2 * FRAMED,
                retired_file_removed: true,
            }
        );

        // The namespace: the retired file is gone, the new one holds exactly the live bytes.
        assert_eq!(
            pack_names(temp.path()),
            ["00000001.pack", "committed", "damaged", "index"]
        );
        assert_eq!(
            fs::metadata(temp.path().join("packs/00000001.pack"))
                .unwrap()
                .len(),
            4 * FRAMED
        );
        assert_eq!(committed(temp.path()), rows(&[(0, 0), (1, 4 * FRAMED)]));
        {
            let state = s.store.state.lock().unwrap();
            assert!(state.files.contains_key(&1) && !state.files.contains_key(&0));
            assert_eq!((state.active, state.end), (1, 4 * FRAMED));
            assert!(state.damaged.is_empty(), "ledger without the retired rows");
            assert!(!state.index_rebuild && !state.dirty && !state.poisoned);
            let on_disk =
                parse_damaged(&fs::read(temp.path().join("packs/damaged")).unwrap()).unwrap();
            assert!(on_disk.is_empty());
        }
        // The live bytes in pack order (C, D, then the repairs A', B'),
        // each served from segment 1.
        let mut expected_offset = HEADER as u64;
        for k in [2, 3, 0, 1] {
            let loc = s.store.location(&s.ids[k]).unwrap().unwrap();
            assert_eq!(loc.segment, 1);
            assert_eq!(loc.offset, expected_offset, "pack order preserved");
            expected_offset += FRAMED;
            assert_eq!(read_record(&s.store, &s.ids[k]), s.bytes[k]);
        }
        assert_eq!(expected_offset, HEADER as u64 + 4 * FRAMED);
        // The index names the new places, and an offline verify is clean.
        offline_verify(temp.path()).unwrap();

        // A start reads the same live set from the boundary alone, and the
        // new segment is the active one: the next record lands in it.
        drop(s.store);
        let (reopened, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(locations.len(), 4);
        assert!(locations.values().all(|loc| loc.segment == 1));
        assert!(!temp.path().join("packs/00000000.pack").exists());
        let (_, next) = put(&reopened, b"next");
        assert_eq!(next.segment, 1);
        assert_eq!(
            reopened.survey().unwrap().segments.len(),
            1,
            "a retired row is no account"
        );
        // `next` is four bytes: HEADER + 4 + TRAILER.
        assert_eq!(
            committed(temp.path()),
            rows(&[(0, 0), (1, 4 * FRAMED + 76)])
        );
    }

    #[test]
    fn reclaim_refuses_damage_waiting_for_repair_and_segments_without_superseded_damage() {
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 4);
        let dir = &s.dir;
        let path = temp.path().join("packs/00000000.pack");
        let before = fs::read(&path).unwrap();

        // Nothing superseded: a GC's candidates are still no authority.
        let refused = s.store.reclaim_segment(dir, 0).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(refused.to_string(), "segment holds no superseded damage");
        assert_eq!(s.store.reclaim(dir).unwrap(), None);
        assert_eq!(fs::read(&path).unwrap(), before);
        // (no ledger file exists before the first damage mark)
        assert_eq!(
            pack_names(temp.path()),
            ["00000000.pack", "committed", "index"]
        );

        // An unknown segment.
        assert_eq!(
            s.store.reclaim_segment(dir, 9).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        // Damage waiting for repair blocks the whole segment, however much
        // else in it is superseded.
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        let (_, _, _) = damage(&s, 2);
        let refused = s.store.reclaim_segment(dir, 0).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "segment holds damage waiting for repair"
        );
        assert_eq!(s.store.reclaim(dir).unwrap(), None);
        assert!(!temp.path().join("packs/00000001.pack").exists());
        // Four originals and two repairs: six records, two superseded, one waiting.
        assert_eq!(committed(temp.path()), rows(&[(0, 6 * FRAMED)]));
        assert_eq!(account(&s, 0).unrepaired_records, 1);

        // Unfenced: a reclaim needs a store whose boundary is current. The
        // engine says so; the policy simply declines.
        let bytes = b"unfenced record";
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(bytes, 0).unwrap();
        s.store
            .append(*blake3::hash(bytes).as_bytes(), bytes.len() as u64, stage)
            .unwrap();
        assert_eq!(
            s.store.reclaim_segment(dir, 0).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(s.store.reclaim(dir).unwrap(), None);
        s.store.sync_pending().unwrap();
        assert!(!temp.path().join("packs/00000001.pack").exists());
    }

    #[test]
    fn policy_rewrites_at_most_one_eligible_segment_per_fence_and_skips_without_room() {
        let temp = tempfile::tempdir().unwrap();
        let mut s = seeded(temp.path(), 4);
        let dir = &s.dir;
        // A second segment, by forcing the rotation branch.
        s.store.state.lock().unwrap().end = SEGMENT_BYTES;
        for n in 0..4 {
            let bytes: Vec<u8> = (0..RECORD).map(|i| (i + 100 + n) as u8).collect();
            let (id, loc) = put(&s.store, &bytes);
            assert_eq!(loc.segment, 1);
            s.bytes.push(bytes);
            s.ids.push(id);
            s.places.push(loc);
        }
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        // The repairs of segment 0 landed in segment 1, so segment 1 holds
        // nine records once three of its own are superseded: more than 30%.
        damage_and_repair(&s, 4);
        damage_and_repair(&s, 5);
        damage_and_repair(&s, 6);
        assert_eq!(account(&s, 1).superseded_records, 3);
        assert_eq!(s.store.survey().unwrap().eligible(), [0, 1]);

        // No room for the rewrite under the floor: the policy declines and
        // changes nothing; this is not an error for the upload it rode.
        let hold = dir.bodies.admit(u64::MAX / 2, || Ok(None)).unwrap();
        assert_eq!(s.store.reclaim(dir).unwrap(), None);
        {
            let state = s.store.state.lock().unwrap();
            assert!(!state.poisoned && !state.dirty);
        }
        drop(hold);

        // One segment per call, lowest first.
        let first = s.store.reclaim(dir).unwrap().unwrap();
        assert_eq!((first.retired, first.created), (0, 2));
        assert_eq!(s.store.survey().unwrap().eligible(), [1]);
        let second = s.store.reclaim(dir).unwrap().unwrap();
        assert_eq!((second.retired, second.created), (1, 3));
        assert_eq!(
            s.store.reclaim(dir).unwrap(),
            None,
            "nothing eligible remains"
        );
        // Segment 0 kept only C and D live (the repairs of A and B went to
        // the then-active segment 1); segment 1 kept six of its nine.
        assert_eq!(
            committed(temp.path()),
            rows(&[(0, 0), (1, 0), (2, 2 * FRAMED), (3, 6 * FRAMED)])
        );
        assert_eq!((first.records, first.superseded_bytes), (2, 2 * FRAMED));
        assert_eq!((second.records, second.superseded_bytes), (6, 3 * FRAMED));
        assert_eq!(
            fs::metadata(temp.path().join("packs/00000003.pack"))
                .unwrap()
                .len(),
            6 * FRAMED
        );
        assert_eq!(
            pack_names(temp.path()),
            [
                "00000002.pack",
                "00000003.pack",
                "committed",
                "damaged",
                "index"
            ]
        );
        for k in 0..8 {
            assert_eq!(read_record(&s.store, &s.ids[k]), s.bytes[k]);
            assert!(s.store.location(&s.ids[k]).unwrap().unwrap().segment >= 2);
        }
        // Rotation from the new active segment lands on a fresh number.
        s.store.state.lock().unwrap().end = SEGMENT_BYTES;
        let (_, next) = put(&s.store, b"next");
        assert_eq!(next.segment, 4);
        offline_verify(temp.path()).unwrap();
        assert_eq!(
            s.store.survey().unwrap().segments.len(),
            3,
            "retired rows are no account"
        );
        drop(s.store);
        let (reopened, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(locations.len(), 9);
        assert_eq!(reopened.survey().unwrap().segments.len(), 3);
    }

    #[test]
    fn readers_keep_their_pinned_inode_and_an_online_scrub_recaptures_across_a_reclaim() {
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        let dir = &s.dir;

        // A reader pinned to segment 0 before the rewrite, one byte in.
        let c = s.ids[2];
        let old_place = s.store.location(&c).unwrap().unwrap();
        assert_eq!(old_place.segment, 0);
        let mut reader = s.store.open_blob(old_place).unwrap();
        let mut first = [0u8; 1];
        reader.read_exact(&mut first).unwrap();
        assert_eq!(first[0], s.bytes[2][0]);
        // Captures taken before the rewrite, one record in: an online scrub
        // (it knows the live store) and an offline one (it does not).
        let mut online = s.store.scrub_scan().unwrap();
        let mut offline = scan::Scan::open(temp.path()).unwrap();
        let read = |scan: &mut scan::Scan| {
            while !scan.finished() {
                scan.step(64 * 1024).unwrap();
            }
        };
        online.step(64 * 1024).unwrap();
        offline.step(64 * 1024).unwrap();

        let done = s.store.reclaim_segment(dir, 0).unwrap();
        assert!(done.retired_file_removed);

        // The old reader finishes with the bytes of its inode, now unlinked.
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        let mut whole = first.to_vec();
        whole.extend(rest);
        assert_eq!(whole, s.bytes[2]);
        // A new reader is served from segment 1.
        assert_eq!(s.store.location(&c).unwrap().unwrap().segment, 1);
        assert_eq!(read_record(&s.store, &c), s.bytes[2]);
        // The online scrub trips over the retired segment, re-captures from
        // the live generation and verifies every record again: clean.
        read(&mut online);
        assert!(online.unrepaired().is_empty());
        // The offline capture refuses rather than verify a generation it
        // cannot know is the store's own doing.
        assert!(offline.step(64 * 1024).is_err());
        let mut fresh = s.store.scrub_scan().unwrap();
        read(&mut fresh);
        assert!(fresh.unrepaired().is_empty());
        // The superseded ids are still served, from their repairs.
        for k in 0..4 {
            assert_eq!(read_record(&s.store, &s.ids[k]), s.bytes[k]);
        }
    }

    /// Gate 9 SHOULDFIX-2: the copy, by far the longest step of a reclaim,
    /// no longer holds the append gate. Uploads and fences proceed beside it
    /// (into the next segment when the rewritten one is the active one), are
    /// committed before its boundary, and belong to its generation.
    #[test]
    fn uploads_and_fences_proceed_beside_the_reclaim_copy() {
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 6);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        assert_eq!(s.store.state.lock().unwrap().active, 0);
        let beside: Landed = Arc::default();
        let store = s.store.clone();
        let dir = s.dir.clone();
        let landed = beside.clone();
        let done = {
            let _hook = install_reclaim_hook(Box::new(move |stage| {
                // After each copied record: one more upload, acknowledged
                // through its own fence while the copy is still running.
                if stage == "record" && landed.lock().unwrap().len() < 3 {
                    let n = landed.lock().unwrap().len();
                    let bytes: Vec<u8> = (0..RECORD).map(|i| (i ^ 0x5a ^ n) as u8).collect();
                    let id = *blake3::hash(&bytes).as_bytes();
                    let loc = repair(&store, id, &bytes);
                    assert_eq!(loc.segment, 2, "appends bypass the copy's segment");
                    assert_eq!(
                        store.state.lock().unwrap().reclaiming,
                        Some(1),
                        "a second reclaim is refused meanwhile"
                    );
                    assert_eq!(store.reclaim(&dir).unwrap(), None);
                    landed.lock().unwrap().push((id, bytes));
                }
                false
            }));
            s.store.reclaim_segment(&s.dir, 0).unwrap()
        };
        assert_eq!((done.retired, done.created, done.records), (0, 1, 6));
        let beside = beside.lock().unwrap();
        assert_eq!(
            beside.len(),
            3,
            "one upload per copied record, three at most"
        );
        for (id, bytes) in beside.iter() {
            assert_eq!(read_record(&s.store, id), *bytes);
            assert_eq!(s.store.location(id).unwrap().unwrap().segment, 2);
        }
        for k in 0..6 {
            assert_eq!(read_record(&s.store, &s.ids[k]), s.bytes[k]);
        }
        let state = s.store.state.lock().unwrap();
        assert_eq!(
            (state.active, state.reclaiming, state.dirty),
            (2, None, false)
        );
        drop(state);
        assert_eq!(
            committed(temp.path()),
            rows(&[(0, 0), (1, 6 * FRAMED), (2, 3 * FRAMED)])
        );
        assert_eq!(
            pack_names(temp.path()),
            [
                "00000001.pack",
                "00000002.pack",
                "committed",
                "damaged",
                "index"
            ]
        );
        offline_verify(temp.path()).unwrap();
        drop(s.store);
        // The generation reopens exact: relocated, beside and repaired.
        let (reopened, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(locations.len(), 9);
        for (id, bytes) in beside.iter() {
            assert_eq!(read_record(&reopened, id), *bytes);
        }
        for k in 0..6 {
            assert_eq!(read_record(&reopened, &s.ids[k]), s.bytes[k]);
        }
        offline_verify(temp.path()).unwrap();
    }

    #[test]
    fn queued_writer_at_survey_cannot_append_to_the_retiring_generation() {
        use std::sync::mpsc::sync_channel;
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        let store = s.store.clone();
        let (start, go) = sync_channel(0);
        let (ready, waiting) = sync_channel(0);
        let (done, ack) = sync_channel(0);
        let writer = std::thread::spawn(move || {
            go.recv().unwrap();
            assert!(matches!(
                store.append_gate.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            ready.send(()).unwrap();
            let result = put(&store, b"queued at survey");
            done.send(()).unwrap();
            result
        });
        {
            let _hook = install_reclaim_hook(Box::new(move |stage| {
                match stage {
                    "surveyed" => {
                        start.send(()).unwrap();
                        waiting.recv().unwrap();
                    }
                    "created" => {
                        ack.recv().unwrap();
                    }
                    _ => (),
                }
                false
            }));
            // Simulate another batch having already appended after our fence.
            let bytes = b"pending";
            let stage = tempfile::tempfile().unwrap();
            stage.write_all_at(bytes, 0).unwrap();
            s.store
                .append(*blake3::hash(bytes).as_bytes(), bytes.len() as u64, stage)
                .unwrap();
            assert!(s.store.reclaim(&s.dir).unwrap().is_some());
        }
        let (id, loc) = writer.join().unwrap();
        assert_eq!(loc.segment, 2);
        drop(s.store);
        let (store, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(locations.len(), 6);
        assert_eq!(read_record(&store, &id), b"queued at survey");
        assert_eq!(
            read_record(&store, blake3::hash(b"pending").as_bytes()),
            b"pending"
        );
        offline_verify(temp.path()).unwrap();
    }

    #[test]
    fn repair_and_mark_during_the_copy_keep_their_say() {
        for also_mark in [false, true] {
            conflicting_copy_reopens(also_mark);
        }
    }

    fn conflicting_copy_reopens(also_mark: bool) {
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 6);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        let store = s.store.clone();
        let (ids, bytes, places) = (s.ids.clone(), s.bytes.clone(), s.places.clone());
        let root = temp.path().to_path_buf();
        let seen = Arc::new(AtomicUsize::new(0));
        let counted = seen.clone();
        let done = {
            let ids = ids.clone();
            let _hook = install_reclaim_hook(Box::new(move |stage| {
                assert_ne!(
                    stage, "switched",
                    "conflicting copy must never become authority"
                );
                if stage != "record" {
                    return false;
                }
                match counted.fetch_add(1, Ordering::SeqCst) + 1 {
                    // Record 2 is copied: its original is damaged, marked
                    // and repaired while the copy goes on.
                    1 => {
                        let path = root.join("packs/00000000.pack");
                        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
                        file.write_all_at(&[bytes[2][0] ^ 0xff], places[2].offset)
                            .unwrap();
                        file.sync_all().unwrap();
                        assert!(store.mark_damaged(&ids[2]).unwrap());
                        let loc = repair(&store, ids[2], &bytes[2]);
                        assert_eq!(loc.segment, 2);
                    }
                    // Independently exercise a changed location with no unrepaired row.
                    2 if also_mark => {
                        let path = root.join("packs/00000000.pack");
                        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
                        file.write_all_at(&[bytes[3][0] ^ 0xff], places[3].offset)
                            .unwrap();
                        file.sync_all().unwrap();
                        assert!(store.mark_damaged(&ids[3]).unwrap());
                        assert!(store.location(&ids[3]).unwrap().is_none());
                    }
                    _ => {}
                }
                false
            }));
            s.store.reclaim_segment(&s.dir, 0).unwrap_err()
        };
        assert_eq!(done.kind(), io::ErrorKind::WouldBlock);
        drop(s.store);
        let (reopened, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(locations.len(), 6 - usize::from(also_mark));
        assert_eq!(locations[&ids[2]].segment, 2);
        assert_eq!(locations.contains_key(&ids[3]), !also_mark);
        assert_eq!(
            reopened
                .survey()
                .unwrap()
                .account(0)
                .unwrap()
                .unrepaired_records,
            u64::from(also_mark)
        );
        for k in [0, 1, 2, 4, 5] {
            assert_eq!(read_record(&reopened, &ids[k]), s.bytes[k]);
        }
        if also_mark {
            repair(&reopened, ids[3], &s.bytes[3]);
        }
        // Retry, this time crashing immediately after the durable switch.
        {
            let _hook = install_reclaim_hook(Box::new(|stage| stage == "switched"));
            assert!(is_crash(&reopened.reclaim_segment(&s.dir, 0).unwrap_err()));
        }
        drop(reopened);
        let (again, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(locations.len(), 6);
        for (id, bytes) in ids.iter().zip(&s.bytes) {
            assert_eq!(read_record(&again, id), *bytes);
        }
        put(&again, b"rebuild derived index");
        offline_verify(temp.path()).unwrap();
    }

    /// Rotation during the copy moves up past the copy's segment, and the
    /// fence beside the copy publishes a gapless boundary that already
    /// names it (with nothing committed in it yet).
    #[test]
    fn rotation_during_the_copy_moves_past_the_copy_and_the_boundary_stays_gapless() {
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 6);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        let store = s.store.clone();
        let root = temp.path().to_path_buf();
        let seen = Arc::new(AtomicUsize::new(0));
        let counted = seen.clone();
        let done = {
            let root = root.clone();
            let _hook = install_reclaim_hook(Box::new(move |stage| {
                if stage != "record" || counted.load(Ordering::SeqCst) > 0 {
                    return false;
                }
                counted.store(1, Ordering::SeqCst);
                let first: Vec<u8> = (0..RECORD).map(|i| (i ^ 0x5a) as u8).collect();
                let loc = repair(&store, *blake3::hash(&first).as_bytes(), &first);
                assert_eq!(loc.segment, 2, "appends land past the copy's segment");
                // The active segment is as good as full: the next append
                // rotates, up and past the copy.
                store.state.lock().unwrap().end = SEGMENT_BYTES;
                let next: Vec<u8> = (0..RECORD).map(|i| (i ^ 0xa5) as u8).collect();
                let id = *blake3::hash(&next).as_bytes();
                let loc = repair(&store, id, &next);
                assert_eq!(loc.segment, 3);
                assert_eq!(read_record(&store, &id), next);
                // The fence beside the copy published a gapless generation.
                assert_eq!(
                    committed(&root),
                    rows(&[(0, 8 * FRAMED), (1, 0), (2, FRAMED), (3, FRAMED)])
                );
                false
            }));
            s.store.reclaim_segment(&s.dir, 0).unwrap()
        };
        assert_eq!((done.retired, done.created, done.records), (0, 1, 6));
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert_eq!(
            committed(&root),
            rows(&[(0, 0), (1, 6 * FRAMED), (2, FRAMED), (3, FRAMED)])
        );
        assert_eq!(
            pack_names(&root),
            [
                "00000001.pack",
                "00000002.pack",
                "00000003.pack",
                "committed",
                "damaged",
                "index"
            ]
        );
        offline_verify(&root).unwrap();
        drop(s.store);
        let (reopened, locations) = PackStore::open(&root).unwrap();
        assert_eq!(locations.len(), 8);
        for k in 0..6 {
            assert_eq!(read_record(&reopened, &s.ids[k]), s.bytes[k]);
        }
        offline_verify(&root).unwrap();
    }

    /// A copy that fails after a fence ran beside it discards its segment
    /// and leaves a gapless boundary behind: its row stays at zero.
    #[test]
    fn a_failed_copy_beside_a_fence_leaves_a_gapless_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 6);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        let store = s.store.clone();
        let root = temp.path().to_path_buf();
        let (ids, bytes, places) = (s.ids.clone(), s.bytes.clone(), s.places.clone());
        let seg0 = fs::read(root.join("packs/00000000.pack")).unwrap();
        let seen = Arc::new(AtomicUsize::new(0));
        let counted = seen.clone();
        let failed = {
            let (root, store, bytes) = (root.clone(), store.clone(), bytes.clone());
            let _hook = install_reclaim_hook(Box::new(move |stage| {
                if stage != "record" || counted.load(Ordering::SeqCst) > 0 {
                    return false;
                }
                counted.store(1, Ordering::SeqCst);
                // An upload beside the copy, fenced: the boundary now names
                // the copy's segment at zero and the active one.
                let beside: Vec<u8> = (0..RECORD).map(|i| (i ^ 0x3c) as u8).collect();
                let loc = repair(&store, *blake3::hash(&beside).as_bytes(), &beside);
                assert_eq!(loc.segment, 2);
                assert_eq!(
                    committed(&root),
                    rows(&[(0, 8 * FRAMED), (1, 0), (2, FRAMED)])
                );
                // The next live record (3) rots under the copy.
                let file = fs::OpenOptions::new()
                    .write(true)
                    .open(root.join("packs/00000000.pack"))
                    .unwrap();
                file.write_all_at(&[bytes[3][0] ^ 0xff], places[3].offset)
                    .unwrap();
                file.sync_all().unwrap();
                false
            }));
            s.store.reclaim_segment(&s.dir, 0)
        };
        assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert_eq!(
            pack_names(&root),
            [
                "00000000.pack",
                "00000002.pack",
                "committed",
                "damaged",
                "index"
            ]
        );
        assert_eq!(
            fs::read(root.join("packs/00000000.pack")).unwrap().len(),
            seg0.len(),
            "the segment to retire is untouched"
        );
        {
            let state = store.state.lock().unwrap();
            assert_eq!(
                (state.reclaiming, state.active, state.dirty),
                (None, 2, false)
            );
            assert_eq!(state.ends.get(&1), Some(&0));
        }
        // The next fence keeps the row at zero; the store goes on.
        let (_, after) = put(&store, b"after");
        assert_eq!(after.segment, 2, "the active stays past the discarded copy");
        assert_eq!(
            committed(&root),
            rows(&[(0, 8 * FRAMED), (1, 0), (2, FRAMED + framed(5))])
        );
        // The rotted record is found and repaired; the generation verifies.
        assert!(store.mark_damaged(&ids[3]).unwrap());
        repair(&store, ids[3], &bytes[3]);
        for k in 0..6 {
            assert_eq!(read_record(&store, &ids[k]), bytes[k]);
        }
        offline_verify(&root).unwrap();
        drop(store);
        let (reopened, locations) = PackStore::open(&root).unwrap();
        assert_eq!(
            locations.len(),
            8,
            "six, the upload beside the copy, and after"
        );
        for k in 0..6 {
            assert_eq!(read_record(&reopened, &ids[k]), bytes[k]);
        }
        offline_verify(&root).unwrap();
    }

    /// Fail each durable publication step before the target can exist. Before
    /// rename the old boundary wins; after rename the reservation wins. Neither
    /// permits a copy or upload to escape the gate on a failed publication.
    #[test]
    fn interrupted_reservation_publication_poisoned_until_restart() {
        for point in [
            "committed-written",
            "committed-synced",
            "committed-renamed",
            "committed-directory-synced",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let s = seeded(temp.path(), 4);
            damage_and_repair(&s, 0);
            damage_and_repair(&s, 1);
            let before = fs::read(temp.path().join("packs/00000000.pack")).unwrap();
            let ledger = fs::read(temp.path().join("packs/damaged")).unwrap();
            {
                let _hook = install_reclaim_hook(Box::new(move |stage| stage == point));
                assert!(is_crash(&s.store.reclaim_segment(&s.dir, 0).unwrap_err()));
            }
            assert!(s.store.state.lock().unwrap().poisoned, "{point}");
            assert!(s.store.sync_pending().is_err(), "{point}: fail closed");
            assert!(!temp.path().join("packs/00000001.pack").exists());
            assert_eq!(
                committed(temp.path()),
                if matches!(point, "committed-written" | "committed-synced") {
                    rows(&[(0, 6 * FRAMED)])
                } else {
                    rows(&[(0, 6 * FRAMED), (1, 0)])
                },
                "{point}"
            );
            drop(s.store);
            let (store, locations) = PackStore::open(temp.path()).unwrap();
            assert_eq!(locations.len(), 4);
            assert_eq!(
                fs::read(temp.path().join("packs/00000000.pack")).unwrap(),
                before
            );
            assert_eq!(fs::read(temp.path().join("packs/damaged")).unwrap(), ledger);
            for (id, bytes) in s.ids.iter().zip(&s.bytes) {
                assert_eq!(read_record(&store, id), *bytes, "{point}");
            }
            offline_verify(temp.path()).unwrap();
            store.reclaim_segment(&s.dir, 0).unwrap();
            offline_verify(temp.path()).unwrap();
            drop(store);
            let (again, locations) = PackStore::open(temp.path()).unwrap();
            assert_eq!(locations.len(), 4);
            for (id, bytes) in s.ids.iter().zip(&s.bytes) {
                assert_eq!(read_record(&again, id), *bytes, "{point}: second restart");
            }
        }
    }

    #[test]
    fn every_crash_cutpoint_reopens_to_the_same_live_set_and_the_reclaim_can_resume() {
        for point in [
            "surveyed", "reserved", "created", "payload", "record", "copied", "switched", "ledger",
            "indexed",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let s = seeded(temp.path(), 4);
            damage_and_repair(&s, 0);
            damage_and_repair(&s, 1);
            let dir = &s.dir;
            let seg0 = temp.path().join("packs/00000000.pack");
            let before = fs::read(&seg0).unwrap();
            assert_eq!(before.len() as u64, 6 * FRAMED);
            let ledger_before = fs::read(temp.path().join("packs/damaged")).unwrap();

            // The process dies at `point`, mid-reclaim, with no cleanup.
            let attempted = {
                let _hook = install_reclaim_hook(Box::new(move |stage| stage == point));
                s.store.reclaim_segment(dir, 0)
            };
            assert!(attempted.is_err(), "{point}: a crash is reported");
            drop(s.store);

            let (reopened, locations) = PackStore::open(temp.path()).unwrap();
            assert_eq!(locations.len(), 4, "{point}: every live record");
            let after = match point {
                // Before the boundary: the new segment was never anything,
                // the old one is byte for byte as it was, the ledger still
                // names the two superseded records, and the rewrite can run.
                // The reservation row, once published, stays: a start keeps the
                // rows gapless and the rewrite resumes into the same number.
                "surveyed" | "reserved" | "created" | "payload" | "record" | "copied" => {
                    assert_eq!(
                        pack_names(temp.path()),
                        ["00000000.pack", "committed", "damaged", "index"],
                        "{point}"
                    );
                    assert_eq!(fs::read(&seg0).unwrap(), before, "{point}: untouched");
                    assert!(locations.values().all(|loc| loc.segment == 0), "{point}");
                    assert_eq!(
                        fs::read(temp.path().join("packs/damaged")).unwrap(),
                        ledger_before
                    );
                    let a = reopened.survey().unwrap().account(0).unwrap();
                    assert_eq!((a.superseded_records, a.unrepaired_records), (2, 0));
                    assert_eq!(
                        committed(temp.path()),
                        if point == "surveyed" {
                            rows(&[(0, 6 * FRAMED)])
                        } else {
                            rows(&[(0, 6 * FRAMED), (1, 0)])
                        },
                        "{point}"
                    );
                    {
                        let state = reopened.state.lock().unwrap();
                        assert_eq!(
                            state.ends.get(&1),
                            if point == "surveyed" { None } else { Some(&0) }
                        );
                        assert_eq!((state.active, state.reclaiming), (0, None));
                    }
                    offline_verify(temp.path()).unwrap();
                    let done = reopened.reclaim_segment(dir, 0).unwrap();
                    assert_eq!((done.retired, done.created, done.records), (0, 1, 4));
                    (0, 1, 4)
                }
                // After the boundary: the boundary is authority. The old
                // file is a leftover a start removes; the ledger file is
                // stale only at `switched`; the derived index is stale until
                // the next fence, which never trusts it.
                "switched" | "ledger" | "indexed" => {
                    assert_eq!(
                        pack_names(temp.path()),
                        ["00000001.pack", "committed", "damaged", "index"],
                        "{point}: leftover removed"
                    );
                    assert!(locations.values().all(|loc| loc.segment == 1), "{point}");
                    assert_eq!(committed(temp.path()), rows(&[(0, 0), (1, 4 * FRAMED)]));
                    let on_disk =
                        parse_damaged(&fs::read(temp.path().join("packs/damaged")).unwrap())
                            .unwrap();
                    assert_eq!(
                        on_disk.len(),
                        if point == "switched" { 2 } else { 0 },
                        "{point}: ledger file"
                    );
                    assert!(
                        reopened.state.lock().unwrap().damaged.is_empty(),
                        "{point}: stale rows dropped"
                    );
                    assert!(
                        reopened.survey().unwrap().account(0).is_none(),
                        "{point}: retired row"
                    );
                    assert_eq!(
                        reopened
                            .survey()
                            .unwrap()
                            .account(1)
                            .unwrap()
                            .superseded_bytes,
                        0
                    );
                    if point == "indexed" {
                        offline_verify(temp.path()).unwrap();
                    } else {
                        assert!(
                            offline_verify(temp.path()).is_err(),
                            "{point}: a stale derived index is reported, never trusted"
                        );
                    }
                    // The next fence completes the rewrite's derived part.
                    let (_, next) = put(&reopened, b"next");
                    assert_eq!(next.segment, 1, "{point}: the new segment is active");
                    offline_verify(temp.path()).unwrap();
                    (0, 1, 5)
                }
                _ => unreachable!(),
            };
            let _ = after;
            for k in 0..4 {
                assert_eq!(
                    read_record(&reopened, &s.ids[k]),
                    s.bytes[k],
                    "{point}: byte-exact"
                );
            }
            // Live records are not eligible for anything, however many a GC
            // may list as candidates: nothing superseded remains.
            assert_eq!(reopened.reclaim(dir).unwrap(), None, "{point}");
            drop(reopened);
            let (_, locations) = PackStore::open(temp.path()).unwrap();
            assert_eq!(
                locations.len(),
                if point == "indexed" || point == "switched" || point == "ledger" {
                    5
                } else {
                    4
                },
                "{point}: stable across starts"
            );
        }
    }

    #[test]
    fn fenced_upload_beside_copy_survives_reclaim_publication_cuts() {
        const ACKED: &[u8] = b"acknowledged beside the copy";
        for (point, switched, stale_index) in [
            ("record", false, false),
            ("copied", false, false),
            ("committed-written", false, false),
            ("committed-synced", false, false),
            ("committed-renamed", true, true),
            ("committed-directory-synced", true, true),
            ("switched", true, true),
            ("ledger", true, true),
            ("indexed", true, false),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let s = seeded(root, 4);
            damage_and_repair(&s, 0);
            damage_and_repair(&s, 1);
            let tail_id = *blake3::hash(ACKED).as_bytes();
            let store = s.store.clone();
            let error = {
                let mut fenced = false;
                let _hook = install_reclaim_hook(Box::new(move |stage| {
                    if stage == "record" && !fenced {
                        let (_, loc) = put(&store, ACKED);
                        assert_eq!(loc.segment, 2, "{point}: append bypassed the copy");
                        fenced = true;
                    }
                    fenced && stage == point
                }));
                s.store.reclaim_segment(&s.dir, 0).unwrap_err()
            };
            assert!(is_crash(&error), "{point}: reached the requested cut");
            drop(s.store);

            let old = if switched { 0 } else { 6 * FRAMED };
            let copy = if switched { 4 * FRAMED } else { 0 };
            let tail = framed(ACKED.len() as u64);
            let boundary = rows(&[(0, old), (1, copy), (2, tail)]);
            assert_eq!(committed(root), boundary, "{point}");
            let (reopened, locations) = PackStore::open(root).unwrap();
            assert_eq!(committed(root), boundary, "{point}: startup kept authority");
            assert_eq!(locations.len(), 5, "{point}");
            let live_segment = u32::from(switched);
            let leftover = 1 - live_segment;
            assert!(
                !root
                    .join("packs")
                    .join(format!("{leftover:08}.pack"))
                    .exists(),
                "{point}"
            );
            for (id, want) in s.ids.iter().zip(&s.bytes) {
                assert_eq!(locations[id].segment, live_segment, "{point}");
                assert_eq!(read_record(&reopened, id), *want, "{point}");
            }
            assert_eq!(locations[&tail_id].segment, 2, "{point}");
            assert_eq!(read_record(&reopened, &tail_id), ACKED, "{point}");
            let mut scrub = reopened.scrub_scan().unwrap();
            let mut scrubbed = std::collections::BTreeSet::new();
            while !scrub.finished() {
                if let Some((id, _)) = scrub.step(64 * 1024).unwrap().blob {
                    assert!(scrubbed.insert(id), "{point}: duplicate scrub id");
                }
            }
            assert!(scrub.unrepaired().is_empty(), "{point}");
            assert!(scrubbed.iter().eq(locations.keys()), "{point}");
            drop(scrub);
            if stale_index {
                let error = offline_verify(root).unwrap_err();
                assert_eq!(
                    error.to_string(),
                    "pack index row differs from the committed records",
                    "{point}"
                );
                put(&reopened, b"refresh derived index");
            } else if !switched {
                offline_verify(root).unwrap();
                let done = reopened.reclaim_segment(&s.dir, 0).unwrap();
                assert_eq!(done.created, 3, "{point}: retry stays past the live tail");
                assert_eq!(
                    committed(root),
                    rows(&[(0, 0), (1, 0), (2, tail), (3, 4 * FRAMED)]),
                    "{point}"
                );
            }
            drop(reopened);
            offline_verify(root).unwrap();
            let (again, _) = PackStore::open(root).unwrap();
            assert_eq!(
                read_record(&again, &tail_id),
                ACKED,
                "{point}: second restart"
            );
            for (id, want) in s.ids.iter().zip(&s.bytes) {
                assert_eq!(read_record(&again, id), *want, "{point}: second restart");
            }
        }
    }

    #[test]
    fn startup_removes_a_retired_leftover_and_scanners_never_open_a_retired_segment() {
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        let ledger_before = fs::read(temp.path().join("packs/damaged")).unwrap();
        let dir = s.dir.clone();
        s.store.reclaim_segment(&dir, 0).unwrap();
        drop(s.store);

        // What a crash between the boundary and the unlink leaves: the old
        // file, with bytes beyond its empty boundary. An offline scan never
        // opens it; a start removes it.
        let seg0 = temp.path().join("packs/00000000.pack");
        fs::write(&seg0, b"leftover bytes of a retired segment").unwrap();
        offline_verify(temp.path()).unwrap();
        let (store, locations) = PackStore::open(temp.path()).unwrap();
        assert!(!seg0.exists());
        assert_eq!(locations.len(), 4);
        assert!(locations.values().all(|loc| loc.segment == 1));
        assert_eq!(store.survey().unwrap().segments.len(), 1);
        drop(store);

        // The same for stale ledger rows that name the retired segment.
        fs::write(temp.path().join("packs/damaged"), &ledger_before).unwrap();
        offline_verify(temp.path()).unwrap();
        let (store, locations) = PackStore::open(temp.path()).unwrap();
        assert!(store.state.lock().unwrap().damaged.is_empty());
        assert_eq!(locations.len(), 4);
        let mut scrub = store.scrub_scan().unwrap();
        while !scrub.finished() {
            scrub.step(64 * 1024).unwrap();
        }
        assert!(scrub.unrepaired().is_empty());
        // The next fence works over the tolerated rows, and the next real
        // mark republishes the ledger without them.
        put(&store, b"next");
        assert_eq!(
            committed(temp.path()),
            rows(&[(0, 0), (1, 4 * FRAMED + 76)])
        );
        offline_verify(temp.path()).unwrap();
        let path = temp.path().join("packs/00000001.pack");
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.write_all_at(&[0xff], HEADER as u64).unwrap();
        drop(file);
        assert!(store.mark_damaged(&s.ids[2]).unwrap());
        let republished =
            parse_damaged(&fs::read(temp.path().join("packs/damaged")).unwrap()).unwrap();
        assert_eq!(republished.len(), 1);
        assert_eq!(republished.keys().next(), Some(&(1, HEADER as u64)));
    }

    /// The upload that lands in the active segment while a copy runs, the
    /// way a real request would leave it: appended through the gate, not yet
    /// fenced. The copy holds no gate, so the append succeeds at once.
    fn unfenced_upload_beside(store: &PackStore, bytes: &'static [u8]) -> Location {
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(bytes, 0).unwrap();
        let (loc, _) = store
            .append(*blake3::hash(bytes).as_bytes(), bytes.len() as u64, stage)
            .unwrap();
        assert!(store.has_pending().unwrap(), "left unfenced");
        loc
    }

    /// What a start must make of the bytes a crash leaves beside a copy: the
    /// reserved copy and the unfenced upload hold nothing anyone was told of,
    /// both go, the reservation row stays at zero (gapless), every live record
    /// is still served from the segment the policy will retire, with its
    /// ledger intact; the policy can run again into the same reserved number,
    /// and the store verifies before and after.
    fn reopen_beside_the_copy(
        root: &std::path::Path,
        dir: &Directory,
        ids: &[Id],
        bytes: &[Vec<u8>],
        unfenced: &[u8],
    ) {
        let (reopened, locations) = PackStore::open(root).unwrap();
        assert_eq!(locations.len(), 4, "every live record");
        assert!(locations.values().all(|loc| loc.segment == 0));
        for (id, want) in ids.iter().zip(bytes) {
            assert_eq!(read_record(&reopened, id), *want);
        }
        assert_eq!(
            reopened
                .location(blake3::hash(unfenced).as_bytes())
                .unwrap(),
            None,
            "the unfenced upload was never acknowledged"
        );
        assert_eq!(
            pack_names(root),
            ["00000000.pack", "committed", "damaged", "index"],
            "the copy and the unfenced tail hold nothing authoritative"
        );
        assert_eq!(
            committed(root),
            rows(&[(0, 6 * FRAMED), (1, 0)]),
            "the reservation row stays, at zero"
        );
        let account = reopened.survey().unwrap().account(0).unwrap();
        assert_eq!(
            (account.superseded_records, account.unrepaired_records),
            (2, 0),
            "the ledger still names the two superseded records"
        );
        assert!(account.eligible());
        {
            let state = reopened.state.lock().unwrap();
            assert_eq!(
                (state.active, state.reclaiming, state.dirty),
                (0, None, false)
            );
            assert_eq!(state.ends.get(&1), Some(&0));
        }
        // The index on disk still describes segment 0, which is authority.
        offline_verify(root).unwrap();
        // The policy runs again, into the reserved number, and completes.
        let done = reopened.reclaim_segment(dir, 0).unwrap();
        assert_eq!((done.retired, done.created, done.records), (0, 1, 4));
        assert_eq!(committed(root), rows(&[(0, 0), (1, 4 * FRAMED)]));
        assert_eq!(
            pack_names(root),
            ["00000001.pack", "committed", "damaged", "index"]
        );
        for (id, want) in ids.iter().zip(bytes) {
            assert_eq!(read_record(&reopened, id), *want);
        }
        offline_verify(root).unwrap();
        drop(reopened);
        let (again, locations) = PackStore::open(root).unwrap();
        assert_eq!(locations.len(), 4);
        assert!(locations.values().all(|loc| loc.segment == 1));
        for (id, want) in ids.iter().zip(bytes) {
            assert_eq!(read_record(&again, id), *want);
        }
    }

    /// Gate 11 MUSTFIX-1 (Probe 11A): the process dies mid-copy with an
    /// upload appended into the active segment and not yet fenced. Two
    /// uncommitted segment files above one committed row used to be a
    /// permanently ambiguous namespace ("ambiguous uncommitted pack segment").
    #[test]
    fn crash_during_the_copy_beside_an_unfenced_upload_reopens_cleanly() {
        const UNFENCED: &[u8] = b"unfenced beside the copy";
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        let store = s.store.clone();
        let seen = Arc::new(AtomicUsize::new(0));
        let counted = seen.clone();
        let attempted = {
            let _hook = install_reclaim_hook(Box::new(move |stage| {
                if stage != "record" || counted.fetch_add(1, Ordering::SeqCst) != 0 {
                    return false;
                }
                // One request lands in the active segment while the copy
                // streams, appended but not fenced; then the process dies.
                let loc = unfenced_upload_beside(&store, UNFENCED);
                assert_eq!(loc.segment, 2, "the upload bypasses the copy's segment");
                true
            }));
            s.store.reclaim_segment(&s.dir, 0)
        };
        assert!(is_crash(&attempted.unwrap_err()), "a crash: no cleanup");
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert_eq!(
            pack_names(temp.path()),
            [
                "00000000.pack",
                "00000001.pack",
                "00000002.pack",
                "committed",
                "damaged",
                "index"
            ],
            "the copy's segment and the unfenced upload's, side by side"
        );
        let Seeded {
            store,
            dir,
            ids,
            bytes,
            ..
        } = s;
        drop(store);
        reopen_beside_the_copy(temp.path(), &dir, &ids, &bytes, UNFENCED);
    }

    /// Gate 11 MUSTFIX-1, the abandon side: the copy fails its read-back
    /// beside an unfenced upload and discards its segment; the process then
    /// dies before that upload's fence. What is left is an uncommitted segment
    /// above a number nothing names.
    #[test]
    fn an_abandoned_copy_beside_an_unfenced_upload_then_a_crash_reopens_cleanly() {
        const UNFENCED: &[u8] = b"unfenced beside an abandoned copy";
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        let store = s.store.clone();
        let root = temp.path().to_path_buf();
        let seen = Arc::new(AtomicUsize::new(0));
        let counted = seen.clone();
        let failed = {
            let (root, store) = (root.clone(), store.clone());
            let _hook = install_reclaim_hook(Box::new(move |stage| {
                if stage != "record" || counted.fetch_add(1, Ordering::SeqCst) != 0 {
                    return false;
                }
                let loc = unfenced_upload_beside(&store, UNFENCED);
                assert_eq!(loc.segment, 2);
                // A media fault under the copy: the first copied record rots
                // in the fresh segment, so the read-back after the sync fails
                // and the copy is discarded (not a crash: real cleanup).
                let copied = fs::OpenOptions::new()
                    .write(true)
                    .open(root.join("packs/00000001.pack"))
                    .unwrap();
                copied.write_all_at(&[0xff], HEADER as u64).unwrap();
                drop(copied);
                false
            }));
            s.store.reclaim_segment(&s.dir, 0)
        };
        assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::InvalidData);
        // The loop streamed every record from the source; the read-back of the
        // synced target is what caught the rot.
        assert_eq!(seen.load(Ordering::SeqCst), 4);
        // The copy's segment is gone; the unfenced upload is still on disk.
        assert_eq!(
            pack_names(&root),
            [
                "00000000.pack",
                "00000002.pack",
                "committed",
                "damaged",
                "index"
            ]
        );
        {
            let state = store.state.lock().unwrap();
            assert_eq!((state.reclaiming, state.active), (None, 2));
            assert!(state.dirty, "the upload beside the copy is still unfenced");
        }
        let Seeded {
            store,
            dir,
            ids,
            bytes,
            ..
        } = s;
        // The process dies before that upload's fence.
        drop(store);
        reopen_beside_the_copy(&root, &dir, &ids, &bytes, UNFENCED);
    }

    /// The reservation row is the only thing that makes a second segment
    /// above the last committed row unambiguous. Without it, the same bytes
    /// still refuse a start before any recovery cut, and an offline scan
    /// refuses them too: the refusal for unknown segments is not weakened.
    #[test]
    fn two_uncommitted_segments_without_a_reservation_row_still_refuse() {
        const UNFENCED: &[u8] = b"unfenced beside the copy";
        for with_copy in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let s = seeded(temp.path(), 4);
            damage_and_repair(&s, 0);
            damage_and_repair(&s, 1);
            let store = s.store.clone();
            let seen = Arc::new(AtomicUsize::new(0));
            let counted = seen.clone();
            let attempted = {
                let store = store.clone();
                let _hook = install_reclaim_hook(Box::new(move |stage| {
                    if stage != "record" || counted.fetch_add(1, Ordering::SeqCst) != 0 {
                        return false;
                    }
                    unfenced_upload_beside(&store, UNFENCED);
                    true
                }));
                s.store.reclaim_segment(&s.dir, 0)
            };
            assert!(is_crash(&attempted.unwrap_err()));
            drop(s.store);
            if !with_copy {
                fs::remove_file(temp.path().join("packs/00000001.pack")).unwrap();
            }
            // Strike the reservation row: a boundary that names neither file.
            let mut body = String::from("ssync-pack-committed 1\n0 ");
            body.push_str(&format!("{}\n", 6 * FRAMED));
            fs::write(temp.path().join("packs/committed"), checked_bytes(body)).unwrap();
            let before = fs::read(temp.path().join("packs/00000000.pack")).unwrap();
            let unfenced_before = fs::read(temp.path().join("packs/00000002.pack")).unwrap();
            let refused = PackStore::open(temp.path()).err().unwrap();
            assert_eq!(
                format!("{refused:#}"),
                "ambiguous uncommitted pack segment",
                "with_copy={with_copy}"
            );
            assert_eq!(
                fs::read(temp.path().join("packs/00000000.pack")).unwrap(),
                before,
                "refused before any recovery cut"
            );
            assert_eq!(
                fs::read(temp.path().join("packs/00000002.pack")).unwrap(),
                unfenced_before
            );
            assert_eq!(temp.path().join("packs/00000001.pack").exists(), with_copy);
            assert!(scan::Scan::open(temp.path()).is_err());
        }
    }

    #[test]
    fn reclaim_after_a_rolled_back_rotation_keeps_the_boundary_gapless() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let s = seeded(root, 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);

        s.store.force_rotation();
        let payload = b"rolled back";
        let id = *blake3::hash(payload).as_bytes();
        let failure =
            s.store
                .append_verified(id, payload.len() as u64, &payload[..], None, |loc| {
                    assert_eq!(loc.segment, 1);
                    Ok(false)
                });
        assert_eq!(failure.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(!s.store.has_pending().unwrap());
        assert_eq!(
            fs::metadata(root.join("packs/00000001.pack"))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(committed(root), rows(&[(0, 6 * FRAMED)]));

        let done = s.store.reclaim(&s.dir).unwrap().unwrap();
        assert_eq!((done.retired, done.created), (0, 1));
        assert_eq!(committed(root), rows(&[(0, 0), (1, 4 * FRAMED)]));
        drop(s.store);
        let (reopened, locations) = PackStore::open(root).unwrap();
        assert_eq!(locations.len(), 4);
        assert!(!locations.contains_key(&id));
        assert!(locations.values().all(|loc| loc.segment == done.created));
        for (id, want) in s.ids.iter().zip(&s.bytes) {
            assert_eq!(read_record(&reopened, id), *want);
        }
        offline_verify(root).unwrap();
    }

    #[test]
    fn a_crash_after_reserving_past_a_failed_first_append_reopens_cleanly() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let s = seeded(root, 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);

        // The rotation's first append fails before a byte lands: the active
        // segment stays on the new, empty, rowless file.
        s.store.force_rotation();
        let payload = b"never lands";
        let failure =
            s.store
                .append_verified([7; 32], payload.len() as u64, &payload[..], None, |_| {
                    Ok(true)
                });
        assert_eq!(failure.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(!s.store.has_pending().unwrap());
        assert_eq!(
            fs::metadata(root.join("packs/00000001.pack"))
                .unwrap()
                .len(),
            0
        );

        {
            let _hook = install_reclaim_hook(Box::new(|stage| stage == "record"));
            assert!(is_crash(&s.store.reclaim(&s.dir).unwrap_err()));
        }
        assert_eq!(committed(root), rows(&[(0, 6 * FRAMED), (1, 0)]));
        assert_ne!(
            fs::metadata(root.join("packs/00000001.pack"))
                .unwrap()
                .len(),
            0
        );
        assert!(!root.join("packs/00000002.pack").exists());
        drop(s.store);
        let (reopened, locations) = PackStore::open(root).unwrap();
        assert_eq!(locations.len(), 4);
        assert!(locations.values().all(|loc| loc.segment == 0));
        for (id, want) in s.ids.iter().zip(&s.bytes) {
            assert_eq!(read_record(&reopened, id), *want);
        }
        offline_verify(root).unwrap();
    }

    const RESERVATION_CRASH_ROOT: &str = "SSYNC_TEST_RESERVATION_CRASH_ROOT";
    const RESERVATION_CRASH_MARK: &str = "reserved-cut-reached";

    /// Child half of `a_process_killed_at_the_reservation_after_a_failed_rotation_reopens`:
    /// only runs when that test spawns this binary with the env var set. It
    /// seeds, fails a rotation's first append, then really dies (SIGKILL,
    /// no unwinding, no destructors) right after the reservation row lands.
    #[test]
    #[ignore = "child process of the reservation crash regression"]
    fn reservation_crash_child() {
        let scratch = PathBuf::from(std::env::var_os(RESERVATION_CRASH_ROOT).unwrap());
        let root = scratch.join("data");
        fs::create_dir(&root).unwrap();
        let s = seeded(&root, 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        s.store.force_rotation();
        let payload = b"never lands";
        let failure =
            s.store
                .append_verified([7; 32], payload.len() as u64, &payload[..], None, |_| {
                    Ok(true)
                });
        assert_eq!(failure.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(!s.store.has_pending().unwrap());
        assert_eq!(
            fs::metadata(root.join("packs/00000001.pack"))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(committed(&root), rows(&[(0, 6 * FRAMED)]));
        let _hook = install_reclaim_hook(Box::new(move |stage| {
            if stage == "reserved" {
                let mark = scratch.join(RESERVATION_CRASH_MARK);
                fs::write(&mark, stage).unwrap();
                fs::File::open(&mark).unwrap().sync_all().unwrap();
                let me = rustix::process::getpid();
                rustix::process::kill_process(me, rustix::process::Signal::KILL).unwrap();
                unreachable!("SIGKILL returned");
            }
            false
        }));
        let _ = s.store.reclaim(&s.dir);
        panic!("reclaim never reached the reservation cut");
    }

    /// A real process death, not a simulated one, at the reservation cut of a
    /// reclaim that follows a rolled-back rotation: the reopened store keeps
    /// every acknowledged record byte for byte and takes a new append.
    #[test]
    fn a_process_killed_at_the_reservation_after_a_failed_rotation_reopens() {
        use std::os::unix::process::ExitStatusExt;
        let temp = tempfile::tempdir().unwrap();
        let name = format!(
            "{}::reservation_crash_child",
            module_path!().split_once("::").unwrap().1
        );
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--ignored", "--nocapture"])
            .arg("--test-threads=1")
            .env(RESERVATION_CRASH_ROOT, temp.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("reservation crash child timed out");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            status.signal(),
            Some(rustix::process::Signal::KILL.as_raw()),
            "child {status:?}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read(temp.path().join(RESERVATION_CRASH_MARK)).unwrap(),
            b"reserved"
        );

        let root = temp.path().join("data");
        assert_eq!(committed(&root), rows(&[(0, 6 * FRAMED), (1, 0)]));
        // The rolled-back rotation's empty rowless file was removed before
        // numbering, and the copy target was not created yet.
        assert_eq!(
            pack_names(&root)
                .iter()
                .filter(|n| n.ends_with(".pack"))
                .count(),
            1
        );
        assert!(root.join("packs/00000000.pack").exists());

        let acknowledged: Vec<Vec<u8>> = (0..4)
            .map(|n| (0..RECORD).map(|i| (i + n) as u8).collect())
            .collect();
        let (reopened, locations) = PackStore::open(&root).unwrap();
        assert_eq!(locations.len(), acknowledged.len());
        assert!(!locations.contains_key(&[7; 32]));
        for bytes in &acknowledged {
            let id = *blake3::hash(bytes).as_bytes();
            assert_eq!(locations[&id].segment, 0);
            assert_eq!(read_record(&reopened, &id), *bytes);
        }
        offline_verify(&root).unwrap();

        let next = b"appended after the reservation crash".to_vec();
        let (next_id, _) = put(&reopened, &next);
        assert_eq!(read_record(&reopened, &next_id), next);
        drop(reopened);
        let (again, locations) = PackStore::open(&root).unwrap();
        assert_eq!(locations.len(), acknowledged.len() + 1);
        for bytes in acknowledged.iter().chain([&next]) {
            let id = *blake3::hash(bytes).as_bytes();
            assert_eq!(read_record(&again, &id), *bytes);
        }
        offline_verify(&root).unwrap();
    }

    const SWITCHED_CRASH_ROOT: &str = "SSYNC_TEST_SWITCHED_CRASH_ROOT";
    const SWITCHED_CRASH_MARK: &str = "switched-cut-reached";

    /// Child half of `a_process_killed_after_reclaim_switch_before_cleanup_reopens`:
    /// only runs when that test spawns this binary with the env var set. It
    /// seeds, damages and repairs two records, then really dies (SIGKILL, no
    /// unwinding, no destructors) right after the durable reclaim boundary
    /// switch lands and before ledger pruning, index rewrite, or retired
    /// segment unlink cleanup runs.
    #[test]
    #[ignore = "child process of the switched reclaim crash regression"]
    fn switched_reclaim_crash_child() {
        let scratch = PathBuf::from(std::env::var_os(SWITCHED_CRASH_ROOT).unwrap());
        let root = scratch.join("data");
        fs::create_dir(&root).unwrap();
        let s = seeded(&root, 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        assert_eq!(committed(&root), rows(&[(0, 6 * FRAMED)]));
        let _hook = install_reclaim_hook(Box::new(move |stage| {
            if stage == "switched" {
                let mark = scratch.join(SWITCHED_CRASH_MARK);
                fs::write(&mark, stage).unwrap();
                fs::File::open(&mark).unwrap().sync_all().unwrap();
                let me = rustix::process::getpid();
                rustix::process::kill_process(me, rustix::process::Signal::KILL).unwrap();
                unreachable!("SIGKILL returned");
            }
            false
        }));
        let _ = s.store.reclaim(&s.dir);
        panic!("reclaim never reached the switched cut");
    }

    /// A real process death (SIGKILL), not a simulated one, immediately after
    /// the durable reclaim boundary switch and before post-switch cleanup:
    /// the reopened store removes the retired leftover segment, serves every
    /// acknowledged record byte for byte from the new segment, takes a new
    /// append, and reopens cleanly again.
    #[test]
    fn a_process_killed_after_reclaim_switch_before_cleanup_reopens() {
        use std::os::unix::process::ExitStatusExt;
        let temp = tempfile::tempdir().unwrap();
        let name = format!(
            "{}::switched_reclaim_crash_child",
            module_path!().split_once("::").unwrap().1
        );
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--ignored", "--nocapture"])
            .arg("--test-threads=1")
            .env(SWITCHED_CRASH_ROOT, temp.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("switched reclaim crash child timed out");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            status.signal(),
            Some(rustix::process::Signal::KILL.as_raw()),
            "child {status:?}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read(temp.path().join(SWITCHED_CRASH_MARK)).unwrap(),
            b"switched"
        );

        let root = temp.path().join("data");
        // Durable switch landed; retired source segment and stale damaged
        // ledger are still on disk because the child died before cleanup.
        assert_eq!(committed(&root), rows(&[(0, 0), (1, 4 * FRAMED)]));
        assert_eq!(
            pack_names(&root),
            [
                "00000000.pack",
                "00000001.pack",
                "committed",
                "damaged",
                "index"
            ]
        );
        assert_eq!(
            parse_damaged(&fs::read(root.join("packs/damaged")).unwrap())
                .unwrap()
                .len(),
            2
        );

        let acknowledged: Vec<Vec<u8>> = (0..4)
            .map(|n| (0..RECORD).map(|i| (i + n) as u8).collect())
            .collect();
        let (reopened, locations) = PackStore::open(&root).unwrap();
        assert_eq!(
            pack_names(&root),
            ["00000001.pack", "committed", "damaged", "index"]
        );
        assert_eq!(locations.len(), acknowledged.len());
        for bytes in &acknowledged {
            let id = *blake3::hash(bytes).as_bytes();
            assert_eq!(locations[&id].segment, 1);
            assert_eq!(read_record(&reopened, &id), *bytes);
        }
        assert!(reopened.state.lock().unwrap().damaged.is_empty());
        assert!(reopened.survey().unwrap().account(0).is_none());
        assert_eq!(
            reopened
                .survey()
                .unwrap()
                .account(1)
                .unwrap()
                .superseded_bytes,
            0
        );
        // Stale derived index from before the switch is reported, never trusted.
        assert!(offline_verify(&root).is_err());

        let next = b"appended after the switched reclaim crash".to_vec();
        let (next_id, next_loc) = put(&reopened, &next);
        assert_eq!(next_loc.segment, 1);
        assert_eq!(read_record(&reopened, &next_id), next);
        offline_verify(&root).unwrap();

        drop(reopened);
        let (again, locations) = PackStore::open(&root).unwrap();
        assert_eq!(locations.len(), acknowledged.len() + 1);
        for bytes in acknowledged.iter().chain([&next]) {
            let id = *blake3::hash(bytes).as_bytes();
            assert_eq!(locations[&id].segment, 1);
            assert_eq!(read_record(&again, &id), *bytes);
        }
        offline_verify(&root).unwrap();
    }

    #[test]
    fn reclaim_refuses_a_nonempty_rowless_segment_without_removing_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let s = seeded(root, 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);

        // Leave a tracked, rowless segment file behind via a rolled-back rotation,
        // then populate it with unexpected bytes while the store is fenced.
        s.store.force_rotation();
        let payload = b"rolled back";
        let id = *blake3::hash(payload).as_bytes();
        let failure =
            s.store
                .append_verified(id, payload.len() as u64, &payload[..], None, |loc| {
                    assert_eq!(loc.segment, 1);
                    Ok(false)
                });
        assert_eq!(failure.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(!s.store.has_pending().unwrap());
        let rowless_path = root.join("packs/00000001.pack");
        let stray = b"unexpected uncommitted bytes";
        fs::write(&rowless_path, stray).unwrap();
        let committed_before = committed(root);

        let err = s.store.reclaim(&s.dir).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&rowless_path).unwrap(), stray);
        assert_eq!(committed(root), committed_before);
        for (id, want) in s.ids.iter().zip(&s.bytes) {
            assert_eq!(read_record(&s.store, id), *want);
        }
    }

    #[test]
    fn reclaim_refuses_an_untracked_segment_at_target_before_reserving() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let s = seeded(root, 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);

        // An untracked nonempty segment file occupies the next target number on
        // disk without being in `state.files` or `committed`. Reclaim must fail
        // closed before publishing a `1 0` reservation row.
        let untracked_path = root.join("packs/00000001.pack");
        let stray = b"untracked nonempty segment";
        fs::write(&untracked_path, stray).unwrap();
        let committed_before = committed(root);
        let active_before = s.store.state.lock().unwrap().active;

        let err = s.store.reclaim(&s.dir).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&untracked_path).unwrap(), stray);
        assert_eq!(committed(root), committed_before);
        assert_eq!(s.store.state.lock().unwrap().active, active_before);
        for (id, want) in s.ids.iter().zip(&s.bytes) {
            assert_eq!(read_record(&s.store, id), *want);
        }
    }

    #[test]
    fn reclaim_reserves_room_like_an_upload_and_releases_it() {
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        let dir = &s.dir;
        let live = 4 * FRAMED;
        // A sample that cannot hold the rewrite under the floor refuses
        // with StorageFull, before anything is written.
        let refused = dir.bodies.admit_reclaim_for_test(live, (6, 2), false);
        assert_eq!(refused.err().unwrap().kind(), io::ErrorKind::StorageFull);
        assert_eq!(
            pack_names(temp.path()),
            ["00000000.pack", "committed", "damaged", "index"]
        );
        assert!(s.store.state.lock().unwrap().files.len() == 1);
        // The policy turns that refusal into "not now".
        let hold = dir.bodies.admit(u64::MAX / 2, || Ok(None)).unwrap();
        assert_eq!(s.store.reclaim(dir).unwrap(), None);
        drop(hold);
        // Enough room admits exactly the live bytes and the metadata
        // allowance, holds them for the rewrite, and releases them after.
        let room = dir
            .bodies
            .admit_reclaim_for_test(live, (6, 2), true)
            .unwrap();
        assert_eq!(
            room.reserved_bytes(),
            live + crate::packfile::metadata_scratch(6, 2, 1)
        );
        drop(room);
        s.store.reclaim(dir).unwrap().unwrap();
    }

    #[test]
    fn reclaim_refuses_a_poisoned_store() {
        let temp = tempfile::tempdir().unwrap();
        let s = seeded(temp.path(), 4);
        damage_and_repair(&s, 0);
        damage_and_repair(&s, 1);
        let dir = &s.dir;
        s.store.state.lock().unwrap().poisoned = true;
        assert_eq!(s.store.reclaim(dir).unwrap(), None);
        assert_eq!(
            s.store.reclaim_segment(dir, 0).unwrap_err().kind(),
            io::ErrorKind::Other
        );
        assert!(!temp.path().join("packs/00000001.pack").exists());
    }
}
