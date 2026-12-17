//! Non-mutating sequential verification of a captured committed pack prefix.
//! One open segment and one record buffer (< 64 KiB + framing) at a time.
use super::*;
use std::os::unix::fs::MetadataExt;

struct Segment {
    number: u32,
    boundary: u64,
    identity: (u64, u64),
}

/// Re-captures one online scrub may make after the store retired the
/// segment it was walking; beyond it the session fails as before.
const RECAPTURE_LIMIT: u32 = 8;

pub(crate) struct Scan {
    namespace: Option<Namespace>,
    segments: std::collections::VecDeque<Segment>,
    file: Option<File>,
    offset: u64,
    record: Vec<u8>,
    wanted: usize,
    /// Durably recorded damaged records: skipped by their ledger extent.
    damaged: Damaged,
    /// The live store of an online scrub, so a step that trips over a
    /// segment the store retired meanwhile re-captures instead of failing.
    live: Option<std::sync::Arc<crate::packfile::PackStore>>,
    recaptures: u32,
    /// Damaged ids not (yet) superseded by a later valid record.
    unrepaired: std::collections::BTreeSet<Id>,
}

pub(crate) struct Step {
    pub bytes: u64,
    pub blob: Option<(Id, u64)>,
    segment: u32,
    offset: u64,
}

/// Verify the authoritative prefix before comparing the entire canonical index.
/// The offline comparison keeps one location per ID, not the sidecar contents.
pub(crate) fn verify(
    data_root: &Path,
    data: File,
    mut count: impl FnMut(u64),
) -> anyhow::Result<()> {
    let mut scan = Scan::open_at(data_root, data)?;
    let mut locations = BTreeMap::new();
    scan.validate_slice()?;
    while !scan.finished() {
        let step = scan.step_in_slice(64 * 1024)?;
        if let Some((id, length)) = step.blob {
            let loc = Location {
                segment: step.segment,
                offset: step.offset,
                length,
            };
            anyhow::ensure!(
                locations.insert(id, loc).is_none(),
                "duplicate ID in packfiles"
            );
            count(length);
        }
    }
    scan.validate_slice()?;
    anyhow::ensure!(scan.unrepaired().is_empty(), "blob waiting for repair");
    let Some(namespace) = scan.namespace.as_ref() else {
        return Ok(());
    };
    let mut index = match namespace.open_leaf(c"index", false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound && locations.is_empty() => return Ok(()),
        Err(e) => return Err(e).context("pack index"),
    };
    let mut header = [0; index::HEADER.len()];
    index.read_exact(&mut header)?;
    index.rewind()?;
    if header == index::HEADER {
        let mut rows: Vec<_> = locations.into_iter().map(|(id, loc)| (loc, id)).collect();
        rows.sort_by_key(|(loc, _)| (loc.segment, loc.offset));
        check_rows_prefix(
            index::IndexScan::new(index)?,
            rows.into_iter().map(|(loc, id)| (id, loc)),
        )?;
        return Ok(());
    }
    // Legacy v1 remains verifiable without rewriting it.
    // Byte equality against the canonical rows also rejects missing/extra rows,
    // malformed encodings and invalid checksums without trusting index offsets.
    let mut index = io::BufReader::new(index);
    let mut digest = blake3::Hasher::new();
    let mut expect = |line: &str| -> anyhow::Result<()> {
        let mut actual = [0; 128]; // max row: ID + u32 + two u64 fields
        index
            .read_exact(&mut actual[..line.len()])
            .context("short pack index")?;
        anyhow::ensure!(
            &actual[..line.len()] == line.as_bytes(),
            "pack index differs from committed records or checksum"
        );
        Ok(())
    };
    let header = "ssync-pack-index 1\n";
    expect(header)?;
    digest.update(header.as_bytes());
    let mut row = String::new();
    for (id, loc) in locations {
        row.clear();
        write_index_row(&mut row, &id, &loc)?;
        expect(&row)?;
        digest.update(row.as_bytes());
    }
    expect(&format!("checksum {}\n", digest.finalize().to_hex()))?;
    anyhow::ensure!(
        index.read(&mut [0])? == 0,
        "extra bytes after pack index checksum"
    );
    Ok(())
}

/// An interrupted publication can leave the derived v2 index at an earlier,
/// fully checksummed block boundary after the committed boundary is durable.
/// Verify the rows that exist against authority, but do not mutate or reject a
/// sound prefix: startup rebuilds the cache on the next publication. A torn,
/// corrupt, reordered, or otherwise mismatching index still fails closed.
fn check_rows_prefix(
    mut scan: index::IndexScan,
    mut expected: impl Iterator<Item = (Id, Location)>,
) -> anyhow::Result<()> {
    while let Some((found_id, found_loc)) = scan.next()? {
        let (id, loc) = expected
            .next()
            .ok_or_else(|| anyhow::anyhow!("pack index has rows beyond the committed records"))?;
        anyhow::ensure!(
            found_id == id && found_loc == loc,
            "pack index row differs from the committed records"
        );
    }
    Ok(())
}

impl Scan {
    /// Ids recorded damaged with no later valid record seen so far. Complete
    /// only once `finished()`: a repair is always appended after the damage.
    pub fn unrepaired(&self) -> &std::collections::BTreeSet<Id> {
        &self.unrepaired
    }
}

impl Scan {
    pub fn open(data_root: &Path) -> anyhow::Result<Self> {
        Self::open_at(data_root, open_directory(data_root)?)
    }

    pub fn open_at(data_root: &Path, data: File) -> anyhow::Result<Self> {
        Self::capture(Namespace::open(data_root, data, false)?, None)
    }

    pub(super) fn open_live(
        namespace: Namespace,
        store: &std::sync::Arc<crate::packfile::PackStore>,
    ) -> anyhow::Result<Self> {
        let state = store
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("pack store lock poisoned"))?;
        let mut scan = Self::capture(Some(namespace), Some(&state))?;
        scan.live = Some(store.clone());
        Ok(scan)
    }

    fn capture(namespace: Option<Namespace>, live: Option<&State>) -> anyhow::Result<Self> {
        let mut scan = Self {
            namespace: None,
            segments: Default::default(),
            file: None,
            offset: 0,
            record: Vec::new(),
            wanted: HEADER,
            damaged: Damaged::new(),
            unrepaired: Default::default(),
            live: None,
            recaptures: 0,
        };
        let Some(namespace) = namespace else {
            return Ok(scan);
        };
        let boundaries = match namespace.open_leaf(c"committed", false) {
            Ok(mut file) => {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                parse_committed(&bytes)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.into()),
        };
        scan.damaged = match namespace.open_leaf(c"damaged", false) {
            Ok(mut file) => {
                namespace.open_leaf(c"committed", false)?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                parse_damaged(&bytes)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Damaged::new(),
            Err(e) => return Err(e.into()),
        };
        // A row naming a retired segment is the stale leftover of a reclaim
        // that died before republishing the ledger. It names nothing a
        // scan steps and is dropped, exactly as a start drops it.
        scan.damaged
            .retain(|&(segment, _), _| boundaries.get(&segment) != Some(&0));
        for (&(segment, offset), &(length, _)) in &scan.damaged {
            let (start, len) = damaged_record(offset, length);
            anyhow::ensure!(
                boundaries
                    .get(&segment)
                    .is_some_and(|&end| start.checked_add(len).is_some_and(|n| n <= end)),
                "pack damage ledger names bytes outside the committed boundary"
            );
        }
        if let Some(state) = live {
            anyhow::ensure!(
                state.committed == boundaries && state.damaged == scan.damaged,
                "committed pack generation changed"
            );
        }
        // Uncommitted suffixes are never repaired by a read-only scan.
        for entry in namespace.entries()? {
            let entry = entry?;
            let name = entry.file_name();
            let text = name.to_str().context("invalid pack name")?;
            if text == "." || text == ".." {
                continue;
            }
            if text.starts_with('.') || text == "index" || text == "committed" || text == "damaged"
            {
                namespace.open_leaf(name, false)?;
                continue;
            }
            let number = parse_segment_name(text)?;
            anyhow::ensure!(
                boundaries.contains_key(&number)
                    || live.is_some_and(|state| state.files.contains_key(&number)),
                "uncommitted segment requires recovery"
            );
        }
        for (expected, (number, boundary)) in boundaries.into_iter().enumerate() {
            anyhow::ensure!(
                number as usize == expected,
                "invalid pack boundary sequence"
            );
            // A retired row (boundary 0) counts nothing and is never opened:
            // its file is gone, or a crash leftover a start removes.
            if boundary == 0 {
                continue;
            }
            let meta = namespace
                .open_leaf(&segment_name(number), false)?
                .metadata()?;
            anyhow::ensure!(meta.len() >= boundary, "invalid committed segment");
            if let Some(state) = live {
                let pinned = state.files[&number].metadata()?;
                anyhow::ensure!(
                    (pinned.dev(), pinned.ino()) == (meta.dev(), meta.ino()),
                    "committed pack segment generation changed"
                );
            }

            scan.segments.push_back(Segment {
                number,
                boundary,
                identity: (meta.dev(), meta.ino()),
            });
        }
        scan.namespace = Some(namespace);
        Ok(scan)
    }

    pub fn finished(&self) -> bool {
        self.segments.is_empty() && self.damaged.is_empty()
    }

    /// Read at most `budget` bytes; validate a record only once fully buffered.
    /// Appends after capture are ignored. Namespace replacement or truncation
    /// fails closed, rather than reporting a different generation as clean.
    /// The one generation change an online scrub survives is the store's own
    /// retirement of the segment it is walking: see `recapture_if_retired`.
    #[cfg(test)]
    pub fn step(&mut self, budget: u64) -> anyhow::Result<Step> {
        self.step_mode(budget, true)
    }

    /// Revalidate the captured namespace and active segment once at a slice
    /// boundary (and again at slice end), avoiding per-record `/proc/fdinfo`
    /// and ACL overhead during bounded multi-record scrub/verify slices.
    pub fn validate_slice(&mut self) -> anyhow::Result<()> {
        match self.validate_current() {
            Err(e) => match self.recapture_if_retired() {
                Some(()) => Ok(()),
                None => Err(e),
            },
            Ok(()) => Ok(()),
        }
    }

    /// Same as `step`, for callers that already called `validate_slice()` at
    /// slice start and will call it again at slice end. Segment transitions
    /// still validate immediately when opening the next segment.
    pub fn step_in_slice(&mut self, budget: u64) -> anyhow::Result<Step> {
        self.step_mode(budget, false)
    }

    fn step_mode(&mut self, budget: u64, validate_each_step: bool) -> anyhow::Result<Step> {
        match self.step_captured(budget, validate_each_step) {
            Err(e) => match self.recapture_if_retired() {
                Some(()) => Ok(Step {
                    bytes: 0,
                    blob: None,
                    segment: 0,
                    offset: 0,
                }),
                None => Err(e),
            },
            ok => ok,
        }
    }

    fn validate_current(&mut self) -> anyhow::Result<()> {
        let Some(namespace) = self.namespace.as_ref() else {
            return Ok(());
        };
        namespace.validate()?;
        let Some(segment) = self.segments.front() else {
            return Ok(());
        };
        let name = segment_name(segment.number);
        if let Some(file) = &self.file {
            namespace.check_named(&name, Some(file))?;
        } else {
            self.file = Some(namespace.open_leaf(&name, false)?);
        }
        let file = self.file.as_ref().unwrap();
        let meta = file.metadata()?;
        anyhow::ensure!(
            (meta.dev(), meta.ino()) == segment.identity && meta.len() >= segment.boundary,
            "pack generation changed"
        );
        Ok(())
    }

    /// An online scrub walking a segment the store retired meanwhile (its
    /// committed row became `0` and its file was unlinked by a reclaim)
    /// re-captures from the live generation instead of failing. Nothing it
    /// verified before is lost: the new capture verifies every committed
    /// record again, and a real fault resurfaces on that pass. Bounded, so a
    /// store that keeps rewriting cannot spin a session.
    fn recapture_if_retired(&mut self) -> Option<()> {
        let store = self.live.clone()?;
        let front = self.segments.front()?;
        if self.recaptures >= RECAPTURE_LIMIT || !store.retired(front.number) {
            return None;
        }
        let mut fresh = store.scrub_scan().ok()?;
        fresh.recaptures = self.recaptures + 1;
        *self = fresh;
        Some(())
    }

    fn step_captured(&mut self, budget: u64, validate_each_step: bool) -> anyhow::Result<Step> {
        let mut step = Step {
            bytes: 0,
            blob: None,
            segment: 0,
            offset: 0,
        };
        if self.segments.is_empty() {
            anyhow::ensure!(
                self.damaged.is_empty(),
                "damage ledger does not match record boundaries"
            );
            return Ok(step);
        }
        if validate_each_step || self.file.is_none() {
            self.validate_current()?;
        }
        let segment = self.segments.front().expect("checked non-empty");
        step.segment = segment.number;
        step.offset = self.offset + HEADER as u64;
        let file = self.file.as_ref().unwrap();
        if self.record.is_empty()
            && let Some((length, id)) = self
                .damaged
                .remove(&(segment.number, self.offset + HEADER as u64))
        {
            // Recorded damage: never read, never counted as a blob.
            self.unrepaired.insert(id);
            self.offset += damaged_record(self.offset + HEADER as u64, length).1;
            anyhow::ensure!(
                self.offset <= segment.boundary,
                "committed boundary cuts damaged record"
            );
            if self.offset == segment.boundary {
                self.segments.pop_front();
                self.file = None;
                self.offset = 0;
            }
            return Ok(step);
        }
        let n = ((self.wanted - self.record.len()) as u64).min(budget) as usize;
        anyhow::ensure!(
            self.offset + self.record.len() as u64 + n as u64 <= segment.boundary,
            "committed boundary cuts record"
        );
        let old = self.record.len();
        self.record.resize(old + n, 0);
        file.read_exact_at(&mut self.record[old..], self.offset + old as u64)?;
        step.bytes = n as u64;
        if self.record.len() < self.wanted {
            return Ok(step);
        }
        if self.wanted == HEADER {
            anyhow::ensure!(&self.record[..4] == MAGIC, "invalid committed record magic");
            let len = u32::from_be_bytes(self.record[36..40].try_into().unwrap()) as u64;
            anyhow::ensure!((1..MICRO_BLOB).contains(&len), "invalid packed length");
            self.wanted = HEADER + len as usize + TRAILER;
            anyhow::ensure!(
                self.offset + self.wanted as u64 <= segment.boundary,
                "committed boundary cuts record"
            );
        } else {
            let end = self.wanted - TRAILER;
            let id: Id = self.record[4..36].try_into().unwrap();
            anyhow::ensure!(
                blake3::hash(&self.record[..end]).as_bytes() == &self.record[end..]
                    && blake3::hash(&self.record[HEADER..end]).as_bytes() == &id,
                "corrupt committed pack record at {}:{}",
                segment.number,
                self.offset
            );
            self.unrepaired.remove(&id);
            step.blob = Some((id, (end - HEADER) as u64));
            self.offset += self.wanted as u64;
            self.record.clear();
            self.wanted = HEADER;
            if self.offset == segment.boundary {
                self.segments.pop_front();
                self.file = None;
                self.offset = 0;
            }
        }
        Ok(step)
    }
}
