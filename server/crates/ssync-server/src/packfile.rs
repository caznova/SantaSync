//! Crash-recoverable append-only storage for small opaque blobs.
//!
//! Pack records and the separately checksummed committed boundary are durable
//! authorities. Startup refuses damage inside that boundary, and truncates only
//! bytes beyond it. The checked sidecar is a derived index, never authority over
//! pack bytes.
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::Context;

use crate::blobs::Id;
use namespace::{Namespace, open_directory, parse_segment_name, segment_name};

mod namespace;

pub(crate) mod index;
pub(crate) mod lifecycle;
pub(crate) mod scan;

pub(crate) const MICRO_BLOB: u64 = 64 * 1024;
const SEGMENT_BYTES: u64 = 256 * 1024 * 1024;
const HEADER: usize = 40; // magic + id + u32 length
const TRAILER: usize = 32;
const MAGIC: &[u8; 4] = b"S4PK";
pub(crate) const RECORD_OVERHEAD: u64 = (HEADER + TRAILER) as u64;
/// Minimum v2 index block count before geometric compaction triggers on
/// single-PUT heavy workloads (amortized O(1) work, bounded checksum overhead).
const INDEX_COMPACT_MIN_BLOCKS: u64 = 256;
/// Appends a batch may write after its one namespace validation before the
/// pack write namespace is validated again (its fence validates once more
/// before anything is committed). A namespace tampered with mid-batch is
/// thus refused within this many records rather than a whole batch, so at
/// most a few MiB of uncommitted bytes ever reach a replaced generation,
/// and the per-record cost of `/proc/fdinfo` and ACL checks stays amortized.
const NAMESPACE_STRIDE: u32 = 64;

pub(crate) fn metadata_scratch(records: u64, segments: u64, block: u64) -> u64 {
    // Replacement v2 index (including worst-case one-row checksum blocks),
    // damage ledger and boundary, plus an initial empty boundary. Current files
    // already count against statvfs; add rounding and directory slack.
    records
        .saturating_mul(320)
        .saturating_add(segments.saturating_mul(32))
        .saturating_add(3 * 128)
        .saturating_add(block.saturating_mul(6))
}

fn metadata_error(error: anyhow::Error) -> io::Error {
    match error.downcast::<io::Error>() {
        Ok(error) => error,
        Err(error) => io::Error::other(error.to_string()),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Location {
    pub segment: u32,
    pub offset: u64,
    pub length: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PendingAppend {
    pub location: Location,
    id: Id,
    prev_active: u32,
    prev_end: u64,
    prev_segment_end: Option<u64>,
}

struct State {
    files: BTreeMap<u32, File>,
    committed_file: Option<File>,
    index_file: Option<File>,
    locations: BTreeMap<Id, Location>,
    active: u32,
    end: u64,
    dirty: bool,
    dir_dirty: bool,
    committed: BTreeMap<u32, u64>,
    ends: BTreeMap<u32, u64>,
    /// Durable damage ledger: committed records found bad. Never served,
    /// never removed; a repair appends a fresh record for the same id.
    damaged: Damaged,
    /// Records appended and verified since the last fence, in pack order.
    /// They reach the derived index only after the data fence commits them.
    pending_rows: Vec<(Id, Location)>,
    /// Set at startup: the first fence replaces the index in full, because the
    /// previous process may have left it stale, torn or in an older format.
    index_rebuild: bool,
    /// Bytes of the index file this process has verified, a block boundary.
    index_len: u64,
    /// Number of v2 blocks currently in the derived index file.
    index_blocks: u64,
    pending_reservations: Vec<Arc<crate::space::Reservation>>,
    damaged_file: Option<File>,
    /// Verified byte length of the append-only v2 damage ledger.
    damaged_len: u64,
    /// Set when the on-disk damage ledger must be republished in full before
    /// steady-state O(1) appends (first mark, legacy v1 upgrade, or retired rows).
    damaged_rebuild: bool,
    /// Records appended since the last pack write namespace validation.
    unvalidated: u32,
    /// The segment a reclaim is rewriting into, from its creation until the
    /// retired file is unlinked: no second reclaim and no rotation may land
    /// on that number while appends proceed beside the copy.
    reclaiming: Option<u32>,
    poisoned: bool,
}

pub(crate) enum BlobFile {
    Loose(File),
    Packed {
        file: File,
        start: u64,
        length: u64,
        cursor: u64,
    },
}

impl Read for BlobFile {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Loose(file) => file.read(out),
            Self::Packed {
                file,
                length,
                cursor,
                start,
            } => {
                if *cursor >= *length {
                    return Ok(0);
                }
                let n = out.len().min((*length - *cursor) as usize);
                // Cloned descriptors share an OS seek cursor. Positional reads
                // keep each response independent and tied to the pinned inode.
                let read = file.read_at(&mut out[..n], *start + *cursor)?;
                if read == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                *cursor += read as u64;
                Ok(read)
            }
        }
    }
}
impl io::Seek for BlobFile {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Loose(file) => file.seek(from),
            Self::Packed { length, cursor, .. } => {
                let next = match from {
                    SeekFrom::Start(n) => n as i128,
                    SeekFrom::Current(n) => *cursor as i128 + n as i128,
                    SeekFrom::End(n) => *length as i128 + n as i128,
                };
                if !(0..=*length as i128).contains(&next) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                *cursor = next as u64;
                Ok(*cursor)
            }
        }
    }
}

pub(crate) struct PackStore {
    root: PathBuf,
    namespace: Namespace,
    // Serializes append through installed read-back/rollback with group commit.
    // The state mutex alone is insufficient because verification performs I/O
    // after append has released it.
    append_gate: Mutex<()>,
    state: Mutex<State>,
    #[cfg(test)]
    stats: FenceStats,
}

/// Committed records found bad, keyed by (segment, payload offset), with the
/// payload length and id taken from the validated in-memory location.
pub(crate) type Damaged = BTreeMap<(u32, u64), (u64, Id)>;

const DAMAGED_HEADER: &str = "ssync-pack-damaged 1";
const DAMAGED_V2_HEADER: &str = "ssync-pack-damaged 2";
const DAMAGED_V2_HEADER_LINE: &[u8] = b"ssync-pack-damaged 2\n";

fn checked_body(bytes: &[u8], what: &str) -> anyhow::Result<String> {
    let text = std::str::from_utf8(bytes)?;
    let (body, footer) = text
        .rsplit_once("checksum ")
        .with_context(|| format!("missing {what} checksum"))?;
    let digest = footer
        .strip_suffix('\n')
        .with_context(|| format!("invalid {what} footer"))?;
    anyhow::ensure!(
        digest.len() == 64 && blake3::hash(body.as_bytes()).to_hex().as_str() == digest,
        "{what} checksum mismatch"
    );
    Ok(body.to_owned())
}

fn checked_bytes(mut body: String) -> Vec<u8> {
    use std::fmt::Write as _;
    let digest = blake3::hash(body.as_bytes());
    writeln!(&mut body, "checksum {}", digest.to_hex()).expect("string write");
    body.into_bytes()
}

fn parse_damaged_row(line: &str) -> anyhow::Result<((u32, u64), (u64, Id))> {
    let fields: Vec<&str> = line.split(' ').collect();
    anyhow::ensure!(fields.len() == 4, "invalid pack damage ledger row");
    let segment: u32 = fields[0].parse()?;
    let offset: u64 = fields[1].parse()?;
    let length: u64 = fields[2].parse()?;
    let id = crate::parse_id(fields[3])
        .ok()
        .context("invalid pack damage ledger id")?;
    anyhow::ensure!(
        offset >= HEADER as u64 && (1..MICRO_BLOB).contains(&length),
        "invalid pack damage ledger extent"
    );
    Ok(((segment, offset), (length, id)))
}

/// Parse the body of a v2 ledger into its rows and the byte length of its
/// complete, checksummed blocks.
///
/// Only the last block is ever appended in place, so a short write, a full
/// disk or a crash can leave that one block unfinished: a line without its
/// newline, or complete rows without their closing checksum line. Such a tail
/// names nothing that was ever acknowledged (the mark returned an error or the
/// process died) and is reported through the length, which stops at the last
/// complete block; the caller decides what to do with it. Everything before
/// that length is authority and must verify: a complete block whose checksum
/// fails, a malformed complete row, or a duplicate row is corruption and
/// refuses, never a tear.
fn parse_damaged_v2_blocks(body: &str, damaged: &mut Damaged) -> anyhow::Result<usize> {
    let mut block_bytes = String::new();
    let mut block_rows = Vec::new();
    let mut pos = 0usize;
    let mut complete = 0usize;
    while pos < body.len() {
        let rest = &body[pos..];
        // A final line without its newline is the prefix of a torn write.
        let Some(nl) = rest.find('\n') else {
            break;
        };
        let line_with_nl = &rest[..=nl];
        let line = &rest[..nl];
        pos += nl + 1;
        if let Some(digest) = line.strip_prefix("checksum ") {
            anyhow::ensure!(!block_rows.is_empty(), "empty pack damage ledger block");
            anyhow::ensure!(
                digest.len() == 64
                    && blake3::hash(block_bytes.as_bytes()).to_hex().as_str() == digest,
                "pack damage ledger checksum mismatch"
            );
            for (k, v) in block_rows.drain(..) {
                anyhow::ensure!(
                    damaged.insert(k, v).is_none(),
                    "duplicate pack damage ledger row"
                );
            }
            block_bytes.clear();
            complete = pos;
        } else {
            anyhow::ensure!(
                block_rows.len() < index::BLOCK_ROWS,
                "oversized pack damage ledger block"
            );
            block_rows.push(parse_damaged_row(line)?);
            block_bytes.push_str(line_with_nl);
        }
    }
    // Complete rows without their checksum line, or a partial line: an
    // unfinished trailing block, which `complete` excludes.
    Ok(complete)
}

/// The damage ledger a v2 or legacy v1 file holds. A v2 file may end in an
/// unfinished block (see [`parse_damaged_v2_blocks`]); its rows are the
/// complete blocks alone.
pub(crate) fn parse_damaged(bytes: &[u8]) -> anyhow::Result<Damaged> {
    Ok(parse_damaged_prefix(bytes)?.0)
}

/// [`parse_damaged`], with the verified byte length of a v2 ledger: the end
/// of its last complete block. Shorter than the file iff its tail is torn.
pub(crate) fn parse_damaged_prefix(bytes: &[u8]) -> anyhow::Result<(Damaged, u64)> {
    if let Some(rest) = bytes.strip_prefix(DAMAGED_V2_HEADER_LINE) {
        let body = std::str::from_utf8(rest)?;
        let mut damaged = Damaged::new();
        let complete = parse_damaged_v2_blocks(body, &mut damaged)?;
        return Ok((damaged, (bytes.len() - rest.len() + complete) as u64));
    }
    let body = checked_body(bytes, "pack damage ledger")?;
    let mut lines = body.lines();
    anyhow::ensure!(
        lines.next() == Some(DAMAGED_HEADER),
        "unsupported pack damage ledger format"
    );
    let mut damaged = Damaged::new();
    for line in lines {
        let (k, v) = parse_damaged_row(line)?;
        anyhow::ensure!(
            damaged.insert(k, v).is_none(),
            "duplicate pack damage ledger row"
        );
    }
    Ok((damaged, bytes.len() as u64))
}

fn damaged_bytes(damaged: &Damaged) -> Vec<u8> {
    use std::fmt::Write as _;
    let mut out = format!("{DAMAGED_V2_HEADER}\n");
    let mut block = String::new();
    let mut count = 0usize;
    for ((segment, offset), (length, id)) in damaged {
        writeln!(
            &mut block,
            "{segment} {offset} {length} {}",
            hex::encode(id)
        )
        .expect("string write");
        count += 1;
        if count == index::BLOCK_ROWS {
            let digest = blake3::hash(block.as_bytes());
            out.push_str(&block);
            writeln!(&mut out, "checksum {}", digest.to_hex()).expect("string write");
            block.clear();
            count = 0;
        }
    }
    if count != 0 {
        let digest = blake3::hash(block.as_bytes());
        out.push_str(&block);
        writeln!(&mut out, "checksum {}", digest.to_hex()).expect("string write");
    }
    out.into_bytes()
}

fn damaged_v2_row_block(segment: u32, offset: u64, length: u64, id: &Id) -> Vec<u8> {
    use std::fmt::Write as _;
    let row = format!("{segment} {offset} {length} {}\n", hex::encode(id));
    let digest = blake3::hash(row.as_bytes());
    let mut out = String::with_capacity(row.len() + 74);
    out.push_str(&row);
    writeln!(&mut out, "checksum {}", digest.to_hex()).expect("string write");
    out.into_bytes()
}

/// Write `block` whole at `offset`, tracking every byte the filesystem took
/// so a failure can be cut back exactly. A write of zero bytes is an error.
fn append_block(file: &File, block: &[u8], offset: u64) -> io::Result<()> {
    let mut written = 0usize;
    while written < block.len() {
        #[cfg(test)]
        if let Some(result) = damage_write_point(file, &block[written..], offset + written as u64) {
            match result {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => written += n,
                Err(e) => return Err(e),
            }
            continue;
        }
        match file.write_at(&block[written..], offset + written as u64) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Cut `file` back to the verified `offset` and make it durable. False when
/// the on-disk length could not be made to agree: the tail is then unknown.
fn cut_back(file: &File, offset: u64) -> bool {
    file.set_len(offset).and_then(|()| file.sync_all()).is_ok()
        && file.metadata().is_ok_and(|meta| meta.len() == offset)
}

// Deterministic fault injection for tests, in place of the positional write
// of a damage-ledger block or packed record: the hook sees the descriptor, the remaining bytes
// and their offset, and may perform a real partial write or fail. Thread-local
// like the fence hook; compiled out of production builds.
#[cfg(test)]
type DamageWriteHook = Box<dyn FnMut(&File, &[u8], u64) -> Option<io::Result<usize>> + Send>;

#[cfg(test)]
thread_local! {
    static DAMAGE_WRITE_HOOK: std::cell::RefCell<Option<DamageWriteHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn damage_write_point(file: &File, rest: &[u8], offset: u64) -> Option<io::Result<usize>> {
    DAMAGE_WRITE_HOOK.with(|hook| {
        hook.borrow_mut()
            .as_mut()
            .and_then(|f| f(file, rest, offset))
    })
}

/// Installs a damage-ledger write hook for the current thread; dropped on panic.
#[cfg(test)]
pub(crate) struct DamageWriteGuard;

#[cfg(test)]
impl Drop for DamageWriteGuard {
    fn drop(&mut self) {
        DAMAGE_WRITE_HOOK.with(|hook| *hook.borrow_mut() = None);
    }
}

#[cfg(test)]
pub(crate) fn install_damage_write_hook(hook: DamageWriteHook) -> DamageWriteGuard {
    DAMAGE_WRITE_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    DamageWriteGuard
}

/// Record length of a damage ledger entry, from its payload offset/length.
fn damaged_record(offset: u64, length: u64) -> (u64, u64) {
    (
        offset - HEADER as u64,
        HEADER as u64 + length + TRAILER as u64,
    )
}

fn parse_committed(bytes: &[u8]) -> anyhow::Result<BTreeMap<u32, u64>> {
    let text = std::str::from_utf8(bytes)?;
    let (body, footer) = text
        .rsplit_once("checksum ")
        .context("missing committed boundary checksum")?;
    let digest = footer
        .strip_suffix('\n')
        .context("invalid committed boundary footer")?;
    anyhow::ensure!(
        digest.len() == 64 && blake3::hash(body.as_bytes()).to_hex().as_str() == digest,
        "committed boundary checksum mismatch"
    );
    let mut lines = body.lines();
    anyhow::ensure!(
        lines.next() == Some("ssync-pack-committed 1"),
        "unsupported committed boundary format"
    );
    let mut boundaries = BTreeMap::new();
    for line in lines {
        let (segment, end) = line
            .split_once(' ')
            .context("invalid committed boundary row")?;
        anyhow::ensure!(!end.contains(' '), "invalid committed boundary row");
        let segment: u32 = segment.parse()?;
        let end: u64 = end.parse()?;
        anyhow::ensure!(
            boundaries.insert(segment, end).is_none(),
            "duplicate committed boundary segment"
        );
    }
    Ok(boundaries)
}

fn write_index_row(out: &mut String, id: &Id, loc: &Location) -> std::fmt::Result {
    use std::fmt::Write as _;
    writeln!(
        out,
        "{} {} {} {}",
        hex::encode(id),
        loc.segment,
        loc.offset,
        loc.length
    )
}

struct CachedV2Index {
    by_segment: BTreeMap<u32, Vec<(Id, Location)>>,
    verified_bytes: u64,
    verified_blocks: u64,
    clean_eof: bool,
}

fn load_cached_v2_index(file: File) -> Option<CachedV2Index> {
    let file_len = file.metadata().ok()?.len();
    let mut scan = index::IndexScan::new(file).ok()?;
    let mut by_segment: BTreeMap<u32, Vec<(Id, Location)>> = BTreeMap::new();
    let mut prev: Option<(u32, u64)> = None;
    let clean_eof = loop {
        match scan.next() {
            Ok(Some((id, loc))) => {
                if let Some(p) = prev
                    && (loc.segment, loc.offset) <= p
                {
                    return None;
                }
                prev = Some((loc.segment, loc.offset));
                by_segment.entry(loc.segment).or_default().push((id, loc));
            }
            Ok(None) => break true,
            Err(_) => break false,
        }
    };
    let (verified_bytes, verified_blocks) = scan.verified_progress();
    let clean_eof = clean_eof && verified_bytes == file_len;
    Some(CachedV2Index {
        by_segment,
        verified_bytes,
        verified_blocks,
        clean_eof,
    })
}

fn verify_anchor_record(file: &mut File, expected_id: &Id, loc: &Location) -> anyhow::Result<()> {
    let record_start = loc
        .offset
        .checked_sub(HEADER as u64)
        .context("invalid record offset")?;
    file.seek(SeekFrom::Start(record_start))?;
    let mut header = [0u8; HEADER];
    file.read_exact(&mut header)?;
    anyhow::ensure!(&header[..4] == MAGIC, "corrupt anchor record magic");
    let id: Id = header[4..36].try_into().unwrap();
    let len = u32::from_be_bytes(header[36..40].try_into().unwrap()) as u64;
    anyhow::ensure!(
        &id == expected_id && len == loc.length && (1..MICRO_BLOB).contains(&len),
        "anchor record header mismatch"
    );
    let mut hasher = blake3::Hasher::new();
    hasher.update(&header);
    let mut blob_hash = blake3::Hasher::new();
    let mut left = len;
    let mut buf = [0u8; 64 * 1024];
    while left != 0 {
        let n = left.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n])?;
        hasher.update(&buf[..n]);
        blob_hash.update(&buf[..n]);
        left -= n as u64;
    }
    let mut checksum = [0u8; TRAILER];
    file.read_exact(&mut checksum)?;
    anyhow::ensure!(
        hasher.finalize().as_bytes() == &checksum
            && blob_hash.finalize().as_bytes() == expected_id,
        "anchor record digest mismatch"
    );
    Ok(())
}

fn verify_sealed_segment_index(
    file: &mut File,
    segment: u32,
    boundary: u64,
    rows: &[(Id, Location)],
) -> anyhow::Result<()> {
    anyhow::ensure!(!rows.is_empty(), "empty sealed segment rows");
    let mut cursor = 0u64;
    for (_, loc) in rows {
        anyhow::ensure!(
            loc.segment == segment
                && (1..MICRO_BLOB).contains(&loc.length)
                && loc.offset == cursor + HEADER as u64,
            "non-contiguous sealed segment index row"
        );
        cursor = cursor
            .checked_add(HEADER as u64 + loc.length + TRAILER as u64)
            .context("segment offset overflow")?;
    }
    anyhow::ensure!(cursor == boundary, "sealed segment index end mismatch");
    let (first_id, first_loc) = &rows[0];
    verify_anchor_record(file, first_id, first_loc)?;
    if rows.len() > 1 {
        let (last_id, last_loc) = &rows[rows.len() - 1];
        verify_anchor_record(file, last_id, last_loc)?;
    }
    Ok(())
}

impl PackStore {
    pub(crate) fn scrub_scan(self: &std::sync::Arc<Self>) -> anyhow::Result<scan::Scan> {
        {
            let state = self.state.lock().unwrap();
            anyhow::ensure!(!state.poisoned, "pack store is poisoned");
            self.validate_write_namespace(&state)?;
        }
        scan::Scan::open_live(self.namespace.try_clone()?, self)
    }

    /// Whether the committed boundary counts nothing for `segment`: retired
    /// by a reclaim of this process, or never committed.
    pub(crate) fn retired(&self, segment: u32) -> bool {
        self.state
            .lock()
            .map(|state| lifecycle::retired(&state.committed, segment))
            .unwrap_or(false)
    }

    #[cfg(test)]
    pub fn open(
        data_root: &Path,
    ) -> anyhow::Result<(std::sync::Arc<Self>, BTreeMap<Id, Location>)> {
        Self::open_locked(data_root, open_directory(data_root)?)
    }

    pub fn open_locked(
        data_root: &Path,
        data: File,
    ) -> anyhow::Result<(std::sync::Arc<Self>, BTreeMap<Id, Location>)> {
        crate::directory::check_shape(data_root)?;
        let namespace = Namespace::open(data_root, data, true)?.expect("create packs");
        let mut files = BTreeMap::new();
        let mut committed_file = None;
        let mut index_file = None;
        let mut damaged_file = None;
        // Inspect the entire namespace and pin each authority before any recovery cut.
        for entry in namespace.entries()? {
            let entry = entry?;
            let name = entry.file_name();
            match name.to_str()? {
                "." | ".." => (),
                "committed" => committed_file = Some(namespace.open_leaf(name, false)?),
                "index" => index_file = Some(namespace.open_leaf(name, false)?),
                "damaged" => damaged_file = Some(namespace.open_leaf(name, false)?),
                name_text if name_text.starts_with('.') => {
                    // Legacy crash scratch and unrelated dotfiles are never removed.
                    namespace.open_leaf(name, false)?;
                }
                name_text => {
                    let number = parse_segment_name(name_text)?;
                    files.insert(number, namespace.open_leaf(name, true)?);
                }
            }
        }
        let committed = if let Some(mut file) = committed_file.as_ref() {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            parse_committed(&bytes)?
        } else {
            anyhow::ensure!(
                files.is_empty(),
                "pack data without a committed boundary; refusing ambiguous recovery"
            );
            BTreeMap::new()
        };
        let (damaged, damaged_len, damaged_rebuild) = if let Some(mut file) = damaged_file.as_ref()
        {
            anyhow::ensure!(
                committed_file.is_some(),
                "pack damage ledger without committed boundary"
            );
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            let is_v2 = bytes.starts_with(DAMAGED_V2_HEADER_LINE);
            // `damaged_len` is the verified length: the end of the last
            // complete block. A v2 file longer than that ends in the
            // unfinished block of an append that never completed; it is cut
            // below, under namespace validation, like a pack's torn tail.
            let (mut ledger, verified_len) = parse_damaged_prefix(&bytes)?;
            let before_retain = ledger.len();
            // A row naming a retired segment is the stale leftover of a
            // reclaim that died before republishing the ledger: it names
            // nothing and is dropped, never matched.
            ledger.retain(|&(segment, _), _| committed.get(&segment) != Some(&0));
            let had_retired = ledger.len() != before_retain;
            if is_v2 && !had_retired {
                (ledger, verified_len, false)
            } else {
                (ledger, 0, true)
            }
        } else {
            (Damaged::new(), 0, true)
        };
        for &(segment, offset) in damaged.keys() {
            let (length, _) = damaged[&(segment, offset)];
            let (start, len) = damaged_record(offset, length);
            anyhow::ensure!(
                committed.get(&segment).is_some_and(|&boundary| start
                    .checked_add(len)
                    .is_some_and(|end| end <= boundary)),
                "pack damage ledger names bytes outside the committed boundary"
            );
        }
        let mut unmatched_damage = damaged.len();
        for (expected, (&number, &boundary)) in committed.iter().enumerate() {
            anyhow::ensure!(
                number as usize == expected,
                "ambiguous gap in committed pack segments"
            );
            // A retired row (boundary 0) counts nothing; its file is either
            // gone or a crash leftover removed below.
            if boundary == 0 {
                continue;
            }
            let file = files
                .get(&number)
                .with_context(|| format!("committed pack segment {number} is missing"))?;
            anyhow::ensure!(
                boundary <= file.metadata()?.len(),
                "invalid committed pack boundary"
            );
        }
        let committed_count = committed.len() as u32;
        let last = files.keys().next_back().copied().unwrap_or(0);
        for (&number, file) in &files {
            if !committed.contains_key(&number) {
                anyhow::ensure!(
                    number == committed_count && number == last,
                    "ambiguous uncommitted pack segment"
                );
                anyhow::ensure!(
                    file.metadata()?.len() <= SEGMENT_BYTES,
                    "oversized uncommitted pack segment"
                );
            }
        }
        let cached_index = if damaged.is_empty() {
            index_file
                .as_ref()
                .and_then(|f| f.try_clone().ok())
                .and_then(load_cached_v2_index)
        } else {
            None
        };
        let mut locations = BTreeMap::new();
        let ids: Vec<u32> = files.keys().copied().collect();
        let mut ends = BTreeMap::new();
        let mut truncations = Vec::new();
        let mut all_segments_matched_cache = cached_index
            .as_ref()
            .is_some_and(|c| c.clean_eof && c.by_segment.keys().all(|k| files.contains_key(k)));
        for number in ids {
            let file = files.get_mut(&number).expect("pinned pack descriptor");
            let size = file.metadata()?.len();
            let boundary = committed.get(&number).copied().unwrap_or(0);
            // Closed, immutable segments strictly below `last` with a complete,
            // gapless verified v2 index block sequence and valid anchor records
            // skip full O(segment_bytes) payload hashing at startup (`verify` and
            // `scrub` still perform full cryptographic record scans).
            if number < last
                && boundary > 0
                && size == boundary
                && damaged.is_empty()
                && let Some(cache) = cached_index.as_ref()
                && let Some(seg_rows) = cache.by_segment.get(&number)
                && verify_sealed_segment_index(file, number, boundary, seg_rows).is_ok()
            {
                for &(id, loc) in seg_rows {
                    anyhow::ensure!(
                        locations.insert(id, loc).is_none(),
                        "duplicate id in packfiles"
                    );
                }
                ends.insert(number, boundary);
                continue;
            }
            let mut seg_scanned = Vec::new();
            let mut offset = 0u64;
            while offset < boundary {
                // A record the server durably recorded as damaged (and has
                // reported absent ever since) is skipped by its validated
                // ledger extent, not re-parsed; its bytes are preserved.
                if let Some(&(length, _)) = damaged.get(&(number, offset + HEADER as u64)) {
                    offset += damaged_record(offset + HEADER as u64, length).1;
                    unmatched_damage -= 1;
                    continue;
                }
                let remain = boundary - offset;
                anyhow::ensure!(
                    remain >= HEADER as u64,
                    "committed pack boundary cuts a record header"
                );
                file.seek(SeekFrom::Start(offset))?;
                let mut header = [0u8; HEADER];
                file.read_exact(&mut header)?;
                anyhow::ensure!(
                    &header[..4] == MAGIC,
                    "corrupt committed pack record at {number}:{offset}"
                );
                let id: Id = header[4..36].try_into().unwrap();
                let len = u32::from_be_bytes(header[36..40].try_into().unwrap()) as u64;
                anyhow::ensure!(
                    (1..MICRO_BLOB).contains(&len),
                    "invalid committed packed blob length"
                );
                let record_len = HEADER as u64 + len + TRAILER as u64;
                anyhow::ensure!(
                    record_len <= remain,
                    "committed pack boundary cuts a record"
                );
                let mut hasher = blake3::Hasher::new();
                hasher.update(&header);
                let mut blob_hash = blake3::Hasher::new();
                let mut left = len;
                let mut buf = [0u8; 64 * 1024];
                while left != 0 {
                    let n = left.min(buf.len() as u64) as usize;
                    file.read_exact(&mut buf[..n])?;
                    hasher.update(&buf[..n]);
                    blob_hash.update(&buf[..n]);
                    left -= n as u64;
                }
                let mut checksum = [0u8; TRAILER];
                file.read_exact(&mut checksum)?;
                let valid = hasher.finalize().as_bytes() == &checksum
                    && blob_hash.finalize().as_bytes() == &id;
                anyhow::ensure!(valid, "corrupt committed pack record at {number}:{offset}");
                let loc = Location {
                    segment: number,
                    offset: offset + HEADER as u64,
                    length: len,
                };
                anyhow::ensure!(
                    locations.insert(id, loc).is_none(),
                    "duplicate id in packfiles"
                );
                seg_scanned.push((id, loc));
                offset += record_len;
            }
            anyhow::ensure!(
                offset == boundary,
                "committed pack boundary is not a record boundary"
            );
            if let Some(cache) = cached_index.as_ref() {
                let cached_rows = cache.by_segment.get(&number).map_or(&[][..], Vec::as_slice);
                if cached_rows != seg_scanned.as_slice() {
                    all_segments_matched_cache = false;
                }
            } else {
                all_segments_matched_cache = false;
            }
            if size != boundary {
                truncations.push((number, boundary));
            }
            ends.insert(number, boundary);
        }
        let (initial_index_rebuild, initial_index_len, initial_index_blocks) =
            match cached_index.as_ref() {
                Some(c) if all_segments_matched_cache && !locations.is_empty() => {
                    (false, c.verified_bytes, c.verified_blocks)
                }
                _ => (true, 0, 0),
            };
        anyhow::ensure!(
            unmatched_damage == 0,
            "pack damage ledger does not match committed record boundaries"
        );
        // A retired row has no file; the next fence publishes `ends` as the
        // boundary and must keep the row, gapless.
        for (number, boundary) in &committed {
            ends.entry(*number).or_insert(*boundary);
        }
        let active = last;
        let end = ends.get(&active).copied().unwrap_or(0);
        let store = std::sync::Arc::new(Self {
            root: data_root.join("packs"),
            namespace,
            append_gate: Mutex::new(()),
            state: Mutex::new(State {
                files,
                committed_file,
                index_file,
                locations: locations.clone(),
                active,
                end,
                dirty: false,
                dir_dirty: false,
                committed: committed.clone(),
                ends,
                damaged,
                damaged_file,
                damaged_len,
                damaged_rebuild,
                pending_rows: Vec::new(),
                index_rebuild: initial_index_rebuild,
                index_len: initial_index_len,
                index_blocks: initial_index_blocks,
                pending_reservations: Vec::new(),
                unvalidated: 0,
                reclaiming: None,
                poisoned: false,
            }),
            #[cfg(test)]
            stats: FenceStats::default(),
        });
        {
            let mut state = store.state.lock().unwrap();
            store.validate_write_namespace(&state)?;
            for (number, boundary) in truncations {
                let file = &state.files[&number];
                store
                    .namespace
                    .check_named(&segment_name(number), Some(file))?;
                file.set_len(boundary)?;
                file.sync_all()?;
            }
            // The unfinished trailing block of a damage-ledger append that a
            // crash or a failed write left behind. Nothing in it was ever
            // acknowledged, and every mark after the last complete block is
            // retried by the finding that asked for it; a start cuts it so
            // the next mark appends after verified bytes only. (A ledger to
            // be republished in full is left alone until that publish.)
            if !state.damaged_rebuild
                && let Some(pinned) = state.damaged_file.as_ref()
                && state.damaged_len < pinned.metadata()?.len()
            {
                let writable = store.namespace.open_leaf(c"damaged", true)?;
                store.namespace.check_pinned(&writable, Some(pinned))?;
                writable.set_len(state.damaged_len)?;
                writable.sync_all()?;
                anyhow::ensure!(
                    pinned.metadata()?.len() == state.damaged_len,
                    "pack damage ledger tail was not cut"
                );
            }
            // Nothing stays that the boundary does not count:
            // - a segment file on a retired row (boundary 0, cut to it above)
            //   is either the leftover of a reclaim that published its
            //   boundary and died before unlinking the old file, or the
            //   reserved copy of a reclaim that died before its switch (the
            //   row was published before the file existed, which is what
            //   made this start unambiguous);
            // - an uncommitted segment cut to nothing is a rotation or reclaim
            //   that died before its first record was acknowledged.
            // Neither holds a byte of anyone's: remove them.
            let mut leftovers = Vec::new();
            for (number, file) in state.files.iter() {
                let retired = lifecycle::retired(&state.committed, *number);
                let uncommitted = !state.committed.contains_key(number);
                if retired || (uncommitted && file.metadata()?.len() == 0) {
                    leftovers.push(*number);
                }
            }
            for number in leftovers {
                let file = state.files[&number].try_clone()?;
                store
                    .namespace
                    .remove_segment(&segment_name(number), &file)?;
                state.files.remove(&number);
                if !state.committed.contains_key(&number) {
                    // Never committed: the next fence publishes `ends` as the
                    // boundary and must not grow a row for it.
                    state.ends.remove(&number);
                }
            }
            if !state.files.contains_key(&state.active) {
                state.active = state.files.keys().next_back().copied().unwrap_or(0);
                state.end = state.ends.get(&state.active).copied().unwrap_or(0);
            }
        }
        // The index is only a cache. Never allocate scratch on clean startup,
        // and never make degraded reads depend on rebuilding a stale cache.
        // The next successful publication refreshes it after the data fence.
        Ok((store, locations))
    }

    pub(crate) fn reserve_upload(
        &self,
        dir: &crate::directory::Directory,
        budget: crate::space::UploadBudget,
    ) -> io::Result<crate::space::Reservation> {
        // Keep the pack count snapshot current until the ledger has charged it.
        let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        dir.bodies.reserve_upload(
            budget,
            (
                (state.locations.len() as u64).saturating_add(state.damaged.len() as u64),
                state.files.len() as u64,
            ),
            &dir.root,
        )
    }

    /// Validate the pack write namespace once before a batch of appends.
    pub fn validate_write_namespace_ready(&self) -> io::Result<()> {
        let _gate = self.append_gate.lock().map_err(|_| io::ErrorKind::Other)?;
        let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        if state.poisoned {
            return Err(io::ErrorKind::Other.into());
        }
        self.validate_write_namespace(&state)?;
        state.unvalidated = 0;
        Ok(())
    }

    /// Append and durably fence one record before making its location visible.
    /// Callers hold the blob shard's exclusive publication lock across this
    /// operation, so readers cannot observe a half-published id.
    #[cfg(test)]
    pub fn append(
        &self,
        id: Id,
        length: u64,
        source: File,
    ) -> io::Result<(Location, Option<PendingAppend>)> {
        let record = prepare_record(id, length, source);
        let _gate = self.append_gate.lock().map_err(|_| io::ErrorKind::Other)?;
        self.append_inner(id, length, record, true)
    }

    /// Append, verify the installed bytes, and roll back a failed verification
    /// while excluding all other appends and group commits.
    #[cfg(test)]
    pub fn append_verified(
        &self,
        id: Id,
        length: u64,
        source: impl Read,
        reservation: Option<Arc<crate::space::Reservation>>,
        verify: impl FnOnce(Location) -> io::Result<bool>,
    ) -> io::Result<Location> {
        self.append_verified_inner(id, length, source, reservation, true, verify)
    }

    /// Same as `append_verified`, for callers that already validated the pack
    /// write namespace at the start of their batch turn (the fence still
    /// revalidates before syncing or committing).
    pub fn append_verified_in_turn(
        &self,
        id: Id,
        length: u64,
        source: impl Read,
        reservation: Option<Arc<crate::space::Reservation>>,
        validate_namespace: bool,
        verify: impl FnOnce(Location) -> io::Result<bool>,
    ) -> io::Result<Location> {
        self.append_verified_inner(id, length, source, reservation, validate_namespace, verify)
    }

    fn append_verified_inner(
        &self,
        id: Id,
        length: u64,
        source: impl Read,
        reservation: Option<Arc<crate::space::Reservation>>,
        validate_namespace: bool,
        verify: impl FnOnce(Location) -> io::Result<bool>,
    ) -> io::Result<Location> {
        let record = prepare_record(id, length, source);
        let _gate = self.append_gate.lock().map_err(|_| io::ErrorKind::Other)?;
        let (location, pending) = self.append_inner(id, length, record, validate_namespace)?;
        match verify(location) {
            Ok(true) => {
                if let (Some(_), Some(reservation)) = (pending, reservation) {
                    // A later upload can fence this append if its original
                    // publication failed before reaching sync_pending.
                    // Deduplicate by pointer so a 1024-frame batch holds one
                    // reference instead of 1024 clones.
                    let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                    if !state
                        .pending_reservations
                        .iter()
                        .any(|existing| Arc::ptr_eq(existing, &reservation))
                    {
                        state.pending_reservations.push(reservation);
                    }
                }
                Ok(location)
            }
            Ok(false) => {
                if let Some(pending) = pending {
                    self.rollback_inner(pending)?;
                }
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "installed pack read-back mismatch",
                ))
            }
            Err(error) => {
                if let Some(pending) = pending {
                    self.rollback_inner(pending)?;
                }
                Err(error)
            }
        }
    }

    /// Read back an installed packed record from the pinned segment descriptor
    /// without duplicating the file descriptor, and verify its BLAKE3 digest.
    pub fn verify_installed(&self, loc: Location, id: &Id) -> io::Result<bool> {
        let read = {
            let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
            let file = state
                .files
                .get(&loc.segment)
                .ok_or(io::ErrorKind::NotFound)?;
            let mut buf = vec![0u8; loc.length as usize];
            file.read_exact_at(&mut buf, loc.offset).map(|()| buf)
        };
        match read {
            Ok(buf) => Ok(blake3::hash(&buf).as_bytes() == id),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn append_inner(
        &self,
        id: Id,
        length: u64,
        record: io::Result<Vec<u8>>,
        validate_namespace: bool,
    ) -> io::Result<(Location, Option<PendingAppend>)> {
        if !(1..MICRO_BLOB).contains(&length) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let record_len = HEADER as u64 + length + TRAILER as u64;
        let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        if validate_namespace {
            self.validate_write_namespace(&state)?;
            state.unvalidated = 0;
        } else if state.unvalidated >= NAMESPACE_STRIDE {
            // The batch validated before its first append and its fence
            // validates again before committing; this bounds how far into a
            // replaced namespace an append goes in between.
            self.validate_write_namespace(&state)?;
            state.unvalidated = 0;
        }
        if state.poisoned {
            return Err(io::ErrorKind::Other.into());
        }
        if let Some(loc) = state.locations.get(&id) {
            return Ok((*loc, None));
        }
        let prev_active = state.active;
        let prev_end = state.end;
        if state.end != 0 && state.end + record_len > SEGMENT_BYTES {
            state.active = state
                .active
                .checked_add(1)
                .ok_or(io::ErrorKind::FileTooLarge)?;
            state.end = 0;
        }
        let number = state.active;
        // A reclaim copy holds the number below the active one for as long
        // as appends run beside it; rotation only ever moves up.
        debug_assert_ne!(Some(number), state.reclaiming, "append into a reclaim copy");
        let prev_segment_end = state.ends.get(&number).copied();
        if state.committed_file.is_none() {
            self.write_committed_locked(&BTreeMap::new(), &mut state.committed_file)?;
            state.dir_dirty = true;
        }
        if let std::collections::btree_map::Entry::Vacant(entry) = state.files.entry(number) {
            match self.namespace.create_segment(&segment_name(number)) {
                Ok(file) => {
                    entry.insert(file);
                    state.dir_dirty = true;
                }
                Err(error) => {
                    state.poisoned = true;
                    return Err(error);
                }
            }
        }
        let offset = state.end;
        // A segment shortened underneath the server (media/operator damage)
        // must not grow a hole across acknowledged records. Fail closed; the
        // caller's damage mark already made the affected id absent.
        if state.files[&number].metadata()?.len() < offset {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "active pack segment is shorter than its committed end",
            ));
        }
        // The source was read and hashed before the gate, but its failure
        // surfaces only here, where the read used to run: store errors and an
        // existing id keep precedence over a bad source.
        let record = record?;
        if record.len() as u64 != record_len {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let file = state.files.get_mut(&number).expect("active pack open");
        // ponytail: test builds route the record write through `append_block`
        // so the damage write hook can tear it; production keeps the plain
        // write. Collapse only if tests need the plain write's exact shape.
        #[cfg(test)]
        let write_record = append_block(file, &record, offset);
        #[cfg(not(test))]
        let write_record = file.write_all_at(&record, offset);
        if let Err(error) = write_record {
            if self
                .namespace
                .validate()
                .and_then(|()| {
                    self.namespace
                        .check_named(&segment_name(number), Some(file))
                })
                .and_then(|()| file.set_len(offset))
                .and_then(|()| file.sync_all())
                .is_err()
            {
                state.poisoned = true;
            }
            return Err(error);
        }
        let loc = Location {
            segment: number,
            offset: offset + HEADER as u64,
            length,
        };
        state.end = offset + record_len;
        let end = state.end;
        state.ends.insert(number, end);
        state.locations.insert(id, loc);
        state.pending_rows.push((id, loc));
        state.dirty = true;
        state.unvalidated = state.unvalidated.saturating_add(1);
        Ok((
            loc,
            Some(PendingAppend {
                location: loc,
                id,
                prev_active,
                prev_end,
                prev_segment_end,
            }),
        ))
    }

    /// Roll back an uncommitted `append` whose post-write verification failed.
    /// Poisons the store if truncation or sync fails so nothing can commit past it.
    #[cfg(test)]
    pub fn rollback_append(&self, pending: PendingAppend) -> io::Result<()> {
        let _gate = self.append_gate.lock().map_err(|_| io::ErrorKind::Other)?;
        self.rollback_inner(pending)
    }

    fn rollback_inner(&self, pending: PendingAppend) -> io::Result<()> {
        let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        if let Err(error) = self.validate_write_namespace(&state) {
            state.poisoned = true;
            return Err(error);
        }
        if state.poisoned {
            return Err(io::ErrorKind::Other.into());
        }
        let truncate_to = pending.prev_segment_end.unwrap_or(0);
        let pending_end = pending.location.offset + pending.location.length + TRAILER as u64;
        let current_end = state
            .ends
            .get(&pending.location.segment)
            .copied()
            .unwrap_or(0);
        if state.active != pending.location.segment
            || state.end != pending_end
            || current_end != pending_end
            || state.locations.get(&pending.id) != Some(&pending.location)
            || truncate_to
                < state
                    .committed
                    .get(&pending.location.segment)
                    .copied()
                    .unwrap_or(0)
        {
            state.poisoned = true;
            return Err(io::ErrorKind::Other.into());
        }
        let file = state
            .files
            .get_mut(&pending.location.segment)
            .ok_or(io::ErrorKind::NotFound)?;
        if let Err(error) = file.set_len(truncate_to).and_then(|()| file.sync_all()) {
            state.poisoned = true;
            return Err(error);
        }
        state.locations.remove(&pending.id);
        match state.pending_rows.pop() {
            Some((id, location)) if id == pending.id && location == pending.location => (),
            other => {
                // Only the latest unfenced append can be rolled back; anything
                // else means an indexed row would be silently dropped.
                if let Some(row) = other {
                    state.pending_rows.push(row);
                }
                state.poisoned = true;
                return Err(io::ErrorKind::Other.into());
            }
        }
        state.active = pending.prev_active;
        state.end = pending.prev_end;
        match pending.prev_segment_end {
            Some(end) => {
                state.ends.insert(pending.location.segment, end);
            }
            None => {
                state.ends.remove(&pending.location.segment);
            }
        }
        state.dirty = state.ends != state.committed;
        Ok(())
    }

    fn validate_write_namespace(&self, state: &State) -> io::Result<()> {
        self.namespace.validate()?;
        self.namespace
            .check_named(c"committed", state.committed_file.as_ref())?;
        self.namespace
            .check_named(c"index", state.index_file.as_ref())?;
        self.namespace
            .check_named(c"damaged", state.damaged_file.as_ref())?;
        for (number, file) in &state.files {
            self.namespace
                .check_named(&segment_name(*number), Some(file))?;
        }
        Ok(())
    }

    pub fn directory(&self) -> &Path {
        &self.root
    }

    pub fn sync_directory(&self) -> io::Result<()> {
        self.namespace.sync_directory()?;
        if let Ok(mut state) = self.state.lock() {
            state.dir_dirty = false;
        }
        Ok(())
    }

    pub fn needs_directory_sync(&self) -> bool {
        self.state.lock().map(|s| s.dir_dirty).unwrap_or(true)
    }

    pub fn has_pending(&self) -> io::Result<bool> {
        let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        Ok(state.dirty)
    }

    /// Whether the damage ledger names anything: the cheapest refusal of
    /// the policy step, read under the state lock with no I/O. Only damage
    /// the policy could act on, so a store without it never asks for a
    /// rewrite. Sufficient for skipping, not for eligibility.
    pub(crate) fn has_damage(&self) -> bool {
        self.state
            .lock()
            .map(|state| !state.damaged.is_empty())
            .unwrap_or(false)
    }

    /// One group-commit fence for all records appended since the prior call:
    /// sync the changed segments, publish the committed boundary, then append
    /// one index block. The state mutex is released across every sync, so
    /// readers of committed records never wait on the fence; the append gate
    /// still excludes every other append, rollback and fence throughout.
    pub fn sync_pending(&self) -> io::Result<()> {
        let _gate = self.append_gate.lock().map_err(|_| io::ErrorKind::Other)?;
        self.fence_locked()
    }

    /// The fence itself, for a caller that holds the append gate (a reclaim
    /// rejoining after its copy fences whatever landed meanwhile first).
    fn fence_locked(&self) -> io::Result<()> {
        let outcome = (|| -> io::Result<()> {
            let (changed, committed, mut committed_file, mut index_file) = {
                let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                if state.poisoned {
                    return Err(io::ErrorKind::Other.into());
                }
                if !state.dirty {
                    return Ok(());
                }
                self.validate_write_namespace(&state)?;
                let changed = state
                    .files
                    .iter()
                    .filter(|(number, _)| {
                        // A reclaim copy's segment is reserved at zero committed
                        // bytes: the boundary names it, nothing to sync.
                        state.ends.get(number) != Some(&0)
                            && state.ends.get(number) != state.committed.get(number)
                    })
                    .map(|(_, file)| file.try_clone())
                    .collect::<io::Result<Vec<_>>>()?;
                (
                    changed,
                    state.ends.clone(),
                    state
                        .committed_file
                        .as_ref()
                        .map(File::try_clone)
                        .transpose()?,
                    state.index_file.as_ref().map(File::try_clone).transpose()?,
                )
            };
            // Data before boundary before index: each step is published only
            // after the previous one is durable.
            fence_point("fence_data")?;
            for file in &changed {
                file.sync_all()?;
            }
            fence_point("fence_committed")?;
            self.write_committed_locked(&committed, &mut committed_file)?;
            {
                let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                state.committed = committed.clone();
                state.committed_file = committed_file;
            }
            fence_point("fence_index")?;
            // Plan under the mutex, perform the I/O without it, then apply.
            enum Step {
                Rewrite(Vec<(Location, Id)>),
                Append(Vec<(Id, Location)>, u64),
                None,
            }
            let step = {
                let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                let compact_index = !state.index_rebuild
                    && state.index_blocks >= INDEX_COMPACT_MIN_BLOCKS
                    && state.index_blocks.saturating_mul(2) >= state.locations.len() as u64;
                if state.index_rebuild || compact_index {
                    // Once per process, after damage/reclaim, or when small
                    // single-PUT blocks accumulate past the geometric trigger.
                    Step::Rewrite(
                        state
                            .locations
                            .iter()
                            .map(|(id, loc)| (*loc, *id))
                            .collect(),
                    )
                } else if !state.pending_rows.is_empty() {
                    Step::Append(std::mem::take(&mut state.pending_rows), state.index_len)
                } else {
                    Step::None
                }
            };
            let index_update = match step {
                Step::Rewrite(mut rows) => {
                    let blocks = (rows.len() as u64).div_ceil(index::BLOCK_ROWS as u64);
                    let len = self.rewrite_index(&mut rows, &mut index_file)?;
                    #[cfg(test)]
                    self.stats
                        .index_rewrites
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Some((len, blocks, true))
                }
                Step::Append(rows, offset) => {
                    let added_blocks = (rows.len() as u64).div_ceil(index::BLOCK_ROWS as u64);
                    let len = self.append_index(&rows, offset, index_file.as_ref())?;
                    #[cfg(test)]
                    self.stats
                        .index_appends
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Some((len, added_blocks, false))
                }
                Step::None => None,
            };
            {
                let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
                if let Some((len, blocks, replaced)) = index_update {
                    state.index_len = len;
                    if replaced {
                        state.index_blocks = blocks;
                    } else {
                        state.index_blocks = state.index_blocks.saturating_add(blocks);
                    }
                    state.index_rebuild = false;
                }
                state.index_file = index_file;
                state.pending_rows.clear();
                state.pending_reservations.clear();
                state.committed = committed;
                state.dirty = false;
            }
            #[cfg(test)]
            {
                self.stats
                    .fences
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.stats
                    .data_syncs
                    .fetch_add(changed.len() as u64, std::sync::atomic::Ordering::Relaxed);
                self.stats
                    .committed
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(())
        })();
        if let Err(error) = outcome {
            if let Ok(mut state) = self.state.lock() {
                state.poisoned = true;
                state.pending_reservations.clear();
            }
            return Err(error);
        }
        Ok(())
    }

    /// Durably record the committed record currently indexed for `id` as
    /// damaged, then stop indexing it. Returns false when `id` has no packed
    /// location. Nothing is truncated or deleted: the ledger is updated
    /// (O(1) append of a checksummed v2 block in steady state, or atomic
    /// publish on initial creation/upgrade/reclaim) and read back before the
    /// location disappears, so a later repair append for the same id can never
    /// coexist with an unmarked older record at restart.
    pub fn mark_damaged_with_budget(
        &self,
        id: &Id,
        dir: &crate::directory::Directory,
    ) -> io::Result<bool> {
        self.mark_damaged_inner(id, Some(dir))
    }

    #[cfg(test)]
    pub fn mark_damaged(&self, id: &Id) -> io::Result<bool> {
        self.mark_damaged_inner(id, None)
    }

    fn mark_damaged_inner(
        &self,
        id: &Id,
        dir: Option<&crate::directory::Directory>,
    ) -> io::Result<bool> {
        let _gate = self.append_gate.lock().map_err(|_| io::ErrorKind::Other)?;
        let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        let Some(location) = state.locations.get(id).copied() else {
            return Ok(false);
        };
        if state.poisoned {
            state.pending_reservations.clear();
            return Err(io::ErrorKind::Other.into());
        }
        self.validate_write_namespace(&state)?;
        let (start, len) = damaged_record(location.offset, location.length);
        if state
            .committed
            .get(&location.segment)
            .is_none_or(|&boundary| start + len > boundary)
        {
            // Only acknowledged records are ever indexed for readers.
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "damaged pack record is not committed",
            ));
        }
        let can_append = !state.damaged_rebuild && state.damaged_file.is_some();
        let _lease = if let Some(dir) = dir {
            let (bytes, inodes) = if can_append {
                (256u64, 0u64)
            } else {
                (
                    (state.damaged.len() as u64 + 1)
                        .saturating_mul(160)
                        .saturating_add(128),
                    1u64,
                )
            };
            Some(dir.bodies.reserve_damage_mark(bytes, inodes, &dir.root)?)
        } else {
            None
        };
        if can_append {
            let block =
                damaged_v2_row_block(location.segment, location.offset, location.length, id);
            let offset = state.damaged_len;
            // Write through the pinned generation only: the name must still
            // hold the inode every earlier block was verified through, checked
            // on the descriptor the bytes go to, before the first of them.
            let file = self.namespace.open_leaf(c"damaged", true)?;
            self.namespace
                .check_pinned(&file, state.damaged_file.as_ref())?;
            if file.metadata()?.len() != offset {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "pack damage ledger length changed since last verified block",
                ));
            }
            let published = append_block(&file, &block, offset).and_then(|()| {
                file.sync_all()?;
                self.namespace.validate()?;
                self.namespace.check_named(c"damaged", Some(&file))?;
                let mut verify_buf = vec![0u8; block.len()];
                file.read_exact_at(&mut verify_buf, offset)?;
                if verify_buf != block {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "pack damage ledger read-back mismatch",
                    ));
                }
                Ok(())
            });
            if let Err(error) = published {
                // A short write, a full disk, a lost generation or a wrong
                // read-back never leaves bytes behind the verified boundary:
                // the partial or unverified block is cut back to `offset`.
                // Only when even that fails is the ledger untrusted, and then
                // the store is poisoned; a start cuts the tail itself.
                if !cut_back(&file, offset) {
                    state.poisoned = true;
                }
                return Err(error);
            }
            state.damaged_len = offset + block.len() as u64;
            state
                .damaged
                .insert((location.segment, location.offset), (location.length, *id));
        } else {
            let mut damaged = state.damaged.clone();
            damaged.insert((location.segment, location.offset), (location.length, *id));
            let bytes = damaged_bytes(&damaged);
            self.namespace
                .publish(c"damaged", &mut state.damaged_file, &bytes)?;
            state.damaged = damaged;
            state.damaged_len = bytes.len() as u64;
            state.damaged_rebuild = false;
        }
        state.locations.remove(id);
        // Remove obsolete derived rows on the next publication, including a repair.
        state.index_rebuild = true;
        Ok(true)
    }

    pub fn location(&self, id: &Id) -> io::Result<Option<Location>> {
        let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        Ok(state.locations.get(id).copied())
    }

    pub fn open_loose(file: File) -> BlobFile {
        BlobFile::Loose(file)
    }

    pub fn open_blob(&self, loc: Location) -> io::Result<BlobFile> {
        let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        let file = state
            .files
            .get(&loc.segment)
            .ok_or(io::ErrorKind::NotFound)?;
        let meta = file.metadata()?;
        let end = loc
            .offset
            .checked_add(loc.length)
            .and_then(|n| n.checked_add(TRAILER as u64))
            .ok_or(io::ErrorKind::InvalidData)?;
        if !meta.is_file() || meta.len() < end {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let file = file.try_clone()?;
        Ok(BlobFile::Packed {
            file,
            start: loc.offset,
            length: loc.length,
            cursor: 0,
        })
    }

    /// Append the fence's rows as closed blocks at the verified boundary and
    /// read them back through the index parser before advancing it.
    fn append_index(
        &self,
        rows: &[(Id, Location)],
        offset: u64,
        expected: Option<&File>,
    ) -> io::Result<u64> {
        let append = || -> anyhow::Result<u64> {
            self.namespace.validate()?;
            self.namespace.check_named(c"index", expected)?;
            let file = self.namespace.open_leaf(c"index", true)?;
            let opened = file.metadata()?;
            anyhow::ensure!(
                opened.len() == offset,
                "pack index length changed since the last verified block"
            );
            let mut block = Vec::new();
            write_blocks(&mut block, rows.iter().copied())?;
            file.write_all_at(&block, offset)?;
            file.sync_all()?;
            self.namespace.validate()?;
            self.namespace.check_named(c"index", Some(&file))?;
            check_rows(
                index::IndexScan::at_block_boundary(file.try_clone()?, offset)?,
                rows.iter().copied(),
            )?;
            #[cfg(test)]
            self.stats
                .index_bytes
                .fetch_add(block.len() as u64, std::sync::atomic::Ordering::Relaxed);
            Ok(offset + block.len() as u64)
        };
        append().map_err(metadata_error)
    }

    /// Replace the index from the authoritative locations, streaming bounded
    /// blocks and reading the staged and published files back with the same
    /// parser a verifier uses. Returns the published length.
    fn rewrite_index(
        &self,
        rows: &mut [(Location, Id)],
        expected: &mut Option<File>,
    ) -> io::Result<u64> {
        let mut rewrite = || -> anyhow::Result<u64> {
            rows.sort_by_key(|(loc, _)| (loc.segment, loc.offset));
            let len = self.namespace.publish_stream(
                c"index",
                expected,
                |file| {
                    file.write_all(index::HEADER)?;
                    let body = write_blocks(file, rows.iter().map(|(loc, id)| (*id, *loc)))?;
                    Ok(index::HEADER.len() as u64 + body)
                },
                |file| {
                    check_rows(
                        index::IndexScan::new(file.try_clone()?).map_err(metadata_error)?,
                        rows.iter().map(|(loc, id)| (*id, *loc)),
                    )
                    .map_err(metadata_error)
                },
            )?;
            #[cfg(test)]
            self.stats
                .index_bytes
                .fetch_add(len, std::sync::atomic::Ordering::Relaxed);
            Ok(len)
        };
        rewrite().map_err(metadata_error)
    }

    fn write_committed_locked(
        &self,
        committed: &BTreeMap<u32, u64>,
        expected: &mut Option<File>,
    ) -> io::Result<()> {
        let mut body = String::from("ssync-pack-committed 1\n");
        for (segment, end) in committed {
            use std::fmt::Write as _;
            writeln!(&mut body, "{segment} {end}").expect("format into String");
        }
        self.namespace
            .publish(c"committed", expected, &checked_bytes(body))
    }
}

/// Build one verified record before `append_gate` is taken. Every server
/// caller holds its blob shard's exclusive publication lock across the append,
/// so at most 256 records (each under `HEADER + MICRO_BLOB + TRAILER` bytes,
/// ~16 MiB in total) are alive at once.
fn prepare_record(id: Id, length: u64, mut source: impl Read) -> io::Result<Vec<u8>> {
    if !(1..MICRO_BLOB).contains(&length) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let record_len = HEADER as u64 + length + TRAILER as u64;
    let payload_end = HEADER + length as usize;
    let mut record = vec![0u8; record_len as usize];
    record[..4].copy_from_slice(MAGIC);
    record[4..36].copy_from_slice(&id);
    record[36..40].copy_from_slice(&(length as u32).to_be_bytes());
    source.read_exact(&mut record[HEADER..payload_end])?;
    if blake3::hash(&record[HEADER..payload_end]).as_bytes() != &id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "packed staging hash mismatch",
        ));
    }
    let checksum = *blake3::hash(&record[..payload_end]).as_bytes();
    record[payload_end..].copy_from_slice(&checksum);
    Ok(record)
}

/// Write rows as blocks of at most [`index::BLOCK_ROWS`] rows, each closed by
/// its BLAKE3 checksum line. Returns the bytes written.
fn write_blocks(
    out: &mut impl Write,
    mut rows: impl Iterator<Item = (Id, Location)>,
) -> io::Result<u64> {
    let mut written = 0u64;
    loop {
        let mut hasher = blake3::Hasher::new();
        let mut count = 0usize;
        let mut buffered = Vec::new();
        for (id, loc) in rows.by_ref() {
            let row = format!(
                "{} {} {} {}\n",
                hex::encode(id),
                loc.segment,
                loc.offset,
                loc.length
            );
            hasher.update(row.as_bytes());
            buffered.extend_from_slice(row.as_bytes());
            count += 1;
            if count == index::BLOCK_ROWS {
                break;
            }
        }
        if count == 0 {
            return Ok(written);
        }
        let checksum = format!("checksum {}\n", hasher.finalize().to_hex());
        buffered.extend_from_slice(checksum.as_bytes());
        out.write_all(&buffered)?;
        written += buffered.len() as u64;
    }
}

// Deterministic interleaving hook for tests, fired inside a real fence before
// each durable step while no state mutex is held, so a test can hold a fence
// mid-flight and drive concurrent readers against it. Thread-local like the
// publish hooks in `blobs`; compiled out of production builds.
#[cfg(test)]
type FenceHook = Box<dyn Fn(&'static str) -> Option<io::Result<()>> + Send>;

#[cfg(test)]
thread_local! {
    static FENCE_HOOK: std::cell::RefCell<Option<FenceHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn fence_point(stage: &'static str) -> io::Result<()> {
    if let Some(result) = FENCE_HOOK.with(|hook| hook.borrow().as_ref().and_then(|h| h(stage))) {
        return result;
    }
    Ok(())
}

#[cfg(not(test))]
fn fence_point(stage: &'static str) -> io::Result<()> {
    let _ = stage;
    Ok(())
}

/// Installs a fence hook for the current thread; dropped even on panic.
#[cfg(test)]
pub(crate) struct FenceHookGuard;

#[cfg(test)]
impl Drop for FenceHookGuard {
    fn drop(&mut self) {
        FENCE_HOOK.with(|hook| *hook.borrow_mut() = None);
    }
}

#[cfg(test)]
pub(crate) fn install_fence_hook(hook: FenceHook) -> FenceHookGuard {
    FENCE_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    FenceHookGuard
}

/// Exact durable-step counts of the fences this store performed, so tests can
/// prove a batch pays one fence regardless of how many leaves it touches.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct FenceStats {
    pub fences: std::sync::atomic::AtomicU64,
    pub data_syncs: std::sync::atomic::AtomicU64,
    pub committed: std::sync::atomic::AtomicU64,
    pub index_rewrites: std::sync::atomic::AtomicU64,
    pub index_appends: std::sync::atomic::AtomicU64,
    pub index_bytes: std::sync::atomic::AtomicU64,
}

#[cfg(test)]
impl PackStore {
    /// Force the next append to rotate without writing a 256 MiB fixture.
    /// The real per-segment end remains intact for fencing and recovery.
    pub(crate) fn force_rotation(&self) {
        let _gate = self.append_gate.lock().unwrap();
        self.state.lock().unwrap().end = SEGMENT_BYTES;
    }

    pub(crate) fn fence_stats(&self) -> (u64, u64, u64, u64, u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let s = &self.stats;
        (
            s.fences.load(Relaxed),
            s.data_syncs.load(Relaxed),
            s.committed.load(Relaxed),
            s.index_rewrites.load(Relaxed),
            s.index_appends.load(Relaxed),
            s.index_bytes.load(Relaxed),
        )
    }
}

/// Lockstep comparison of a parsed index against the rows it must contain.
fn check_rows(
    mut scan: index::IndexScan,
    expected: impl Iterator<Item = (Id, Location)>,
) -> anyhow::Result<()> {
    for (id, loc) in expected {
        let (found_id, found_loc) = scan
            .next()?
            .ok_or_else(|| anyhow::anyhow!("pack index is shorter than its rows"))?;
        anyhow::ensure!(
            found_id == id && found_loc == loc,
            "pack index row differs from the appended record"
        );
    }
    anyhow::ensure!(
        scan.next()?.is_none(),
        "pack index has rows beyond the appended records"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, OpenOptions},
        os::unix::fs::MetadataExt,
    };

    fn seed(root: &Path) -> (std::sync::Arc<PackStore>, Id, Location) {
        let (store, _) = PackStore::open(root).unwrap();
        let bytes = b"opaque pack regression";
        let id = *blake3::hash(bytes).as_bytes();
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(bytes, 0).unwrap();
        let (loc, _) = store.append(id, bytes.len() as u64, stage).unwrap();
        store.sync_pending().unwrap();
        (store, id, loc)
    }

    #[test]
    fn readers_pin_generation_and_have_independent_positional_cursors() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _, loc) = seed(temp.path());
        let mut a = store.open_blob(loc).unwrap();
        let path = temp.path().join("packs/00000000.pack");
        fs::rename(&path, path.with_extension("old")).unwrap();
        fs::write(&path, vec![0; 1024]).unwrap();
        let mut b = store.open_blob(loc).unwrap();
        let mut first = [0; 6];
        a.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"opaque");
        b.seek(SeekFrom::Start(7)).unwrap();
        let mut rest = Vec::new();
        b.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"pack regression");
        rest.clear();
        a.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b" pack regression");
        let source = tempfile::tempfile().unwrap();
        source.write_all_at(b"next", 0).unwrap();
        assert!(
            store
                .append(*blake3::hash(b"next").as_bytes(), 4, source)
                .is_err()
        );
    }

    /// The pack format bound is part of the disk contract (PACK_STORAGE.md):
    /// records hold blobs shorter than 64 KiB. A writer that packed 64-128 KiB
    /// single PUTs (the S1 loose corpus) would produce committed records this
    /// build, and every deployed pack-aware build, refuses at startup and in
    /// the verify/scrub scan. Widening it is a format change, never a tuning
    /// constant: the refusal must be explicit and must not mutate the store.
    #[test]
    fn committed_record_at_or_above_the_micro_bound_refuses_without_mutation() {
        for length in [MICRO_BLOB, 128 * 1024] {
            let temp = tempfile::tempdir().unwrap();
            let (store, _, _) = seed(temp.path());
            let payload = vec![0xA5u8; length as usize];
            let id = *blake3::hash(&payload).as_bytes();
            let source = tempfile::tempfile().unwrap();
            source.write_all_at(&payload, 0).unwrap();
            assert_eq!(
                store.append(id, length, source).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "writer accepted a {length}-byte record"
            );
            drop(store);
            // Forge exactly what a widened writer would have committed.
            let packs = temp.path().join("packs");
            let segment = packs.join("00000000.pack");
            let start = fs::metadata(&segment).unwrap().len();
            let mut header = [0u8; HEADER];
            header[..4].copy_from_slice(MAGIC);
            header[4..36].copy_from_slice(&id);
            header[36..40].copy_from_slice(&(length as u32).to_be_bytes());
            let mut hasher = blake3::Hasher::new();
            hasher.update(&header);
            hasher.update(&payload);
            let record = [header.as_slice(), &payload, hasher.finalize().as_bytes()].concat();
            OpenOptions::new()
                .append(true)
                .open(&segment)
                .unwrap()
                .write_all(&record)
                .unwrap();
            let end = start + record.len() as u64;
            fs::write(
                packs.join("committed"),
                checked_bytes(format!("ssync-pack-committed 1\n0 {end}\n")),
            )
            .unwrap();
            let snapshot = |dir: &Path| {
                let mut files: Vec<_> = fs::read_dir(dir)
                    .unwrap()
                    .map(|e| {
                        let path = e.unwrap().path();
                        (path.clone(), fs::read(path).unwrap())
                    })
                    .collect();
                files.sort();
                files
            };
            let before = snapshot(&packs);
            let refused = PackStore::open(temp.path())
                .err()
                .expect("startup accepted");
            assert!(
                refused
                    .to_string()
                    .contains("invalid committed packed blob length"),
                "{refused:#}"
            );
            let mut scan = scan::Scan::open(temp.path()).unwrap();
            let verdict = loop {
                match scan.step(256 * 1024) {
                    Err(e) => break e,
                    Ok(_) => assert!(!scan.finished(), "scan reported {length} clean"),
                }
            };
            assert!(
                verdict.to_string().contains("invalid packed length"),
                "{verdict:#}"
            );
            assert_eq!(snapshot(&packs), before);
        }
    }

    #[test]
    fn hard_link_alias_refuses_before_tail_truncation() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _, _) = seed(temp.path());
        drop(store);
        let path = temp.path().join("packs/00000000.pack");
        fs::hard_link(&path, temp.path().join("sentinel")).unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"suffix")
            .unwrap();
        let before = fs::read(&path).unwrap();
        assert!(PackStore::open(temp.path()).is_err());
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn unsafe_pack_leaves_refuse_before_recovery_mutation() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        for (name, shape) in [
            ("committed", "symlink"),
            ("index", "hard link"),
            ("index", "fifo"),
            (".foreign", "directory"),
            ("00000000.pack", "group writable"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let (store, _, _) = seed(temp.path());
            drop(store);
            let root = temp.path();
            let pack = root.join("packs/00000000.pack");
            let leaf = root.join("packs").join(name);
            let sentinel = root.join("sentinel");
            OpenOptions::new()
                .append(true)
                .open(&pack)
                .unwrap()
                .write_all(b"uncommitted tail")
                .unwrap();
            let before = fs::read(&pack).unwrap();
            match shape {
                "symlink" => {
                    fs::rename(&leaf, &sentinel).unwrap();
                    symlink(&sentinel, &leaf).unwrap();
                }
                "hard link" => fs::hard_link(&leaf, &sentinel).unwrap(),
                "fifo" => {
                    fs::rename(&leaf, &sentinel).unwrap();
                    assert!(
                        std::process::Command::new("mkfifo")
                            .arg(&leaf)
                            .status()
                            .unwrap()
                            .success()
                    );
                }
                "directory" => fs::create_dir(&leaf).unwrap(),
                "group writable" => {
                    fs::set_permissions(&leaf, fs::Permissions::from_mode(0o664)).unwrap()
                }
                _ => unreachable!(),
            }
            let sentinel_before = fs::read(&sentinel).ok();
            assert!(PackStore::open(root).is_err(), "accepted {name}: {shape}");
            assert!(
                scan::Scan::open(root).is_err(),
                "scan accepted {name}: {shape}"
            );
            assert_eq!(fs::read(&pack).unwrap(), before);
            assert_eq!(fs::read(&sentinel).ok(), sentinel_before);
        }
    }

    #[test]
    fn recovery_and_publication_preserve_dotfiles() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _, _) = seed(temp.path());
        drop(store);
        let paths = [
            ".operator-notes",
            ".tmpLegacy",
            ".ssync-pack-00000000000000000000000000000000",
        ]
        .map(|name| temp.path().join("packs").join(name));
        for path in &paths {
            fs::write(path, b"do not remove").unwrap();
        }
        let (store, _) = PackStore::open(temp.path()).unwrap();
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(b"next", 0).unwrap();
        store
            .append(*blake3::hash(b"next").as_bytes(), 4, stage)
            .unwrap();
        store.sync_pending().unwrap();
        for path in &paths {
            assert_eq!(fs::read(path).unwrap(), b"do not remove");
        }
    }

    #[test]
    fn swapped_sidecar_refuses_append_commit_and_rollback() {
        for (name, rollback) in [
            ("index", false),
            ("index", true),
            ("committed", false),
            ("committed", true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let (store, _, _) = seed(temp.path());
            let stage = tempfile::tempfile().unwrap();
            stage.write_all_at(b"pending", 0).unwrap();
            let (_, pending) = store
                .append(*blake3::hash(b"pending").as_bytes(), 7, stage)
                .unwrap();
            let packs = temp.path().join("packs");
            let leaf = packs.join(name);
            let old = packs.join(".previous-sidecar");
            fs::rename(&leaf, &old).unwrap();
            fs::copy(&old, &leaf).unwrap(); // Same bytes, different inode.
            let original = fs::read(&leaf).unwrap();
            let pack = packs.join("00000000.pack");
            let before = fs::read(&pack).unwrap();
            let stage = tempfile::tempfile().unwrap();
            stage.write_all_at(b"next", 0).unwrap();
            assert!(
                store
                    .append(*blake3::hash(b"next").as_bytes(), 4, stage)
                    .is_err()
            );
            if rollback {
                assert!(store.rollback_append(pending.unwrap()).is_err());
            } else {
                assert!(store.sync_pending().is_err());
            }
            assert_eq!(fs::read(pack).unwrap(), before);
            assert_eq!(fs::read(&leaf).unwrap(), original);
            assert_eq!(fs::read(old).unwrap(), original);
        }
    }

    #[test]
    fn swapped_pack_directory_refuses_publication_without_redirecting_reads() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _, location) = seed(temp.path());
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(b"pending", 0).unwrap();
        store
            .append(*blake3::hash(b"pending").as_bytes(), 7, stage)
            .unwrap();
        let packs = temp.path().join("packs");
        let original = temp.path().join("saved");
        fs::rename(&packs, &original).unwrap();
        fs::create_dir(&packs).unwrap();
        let committed = fs::read(original.join("committed")).unwrap();
        fs::write(packs.join("committed"), b"sentinel").unwrap();
        assert!(store.sync_pending().is_err());
        assert_eq!(fs::read(packs.join("committed")).unwrap(), b"sentinel");
        assert_eq!(fs::read(original.join("committed")).unwrap(), committed);
        let mut bytes = Vec::new();
        store
            .open_blob(location)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"opaque pack regression");
    }

    #[test]
    fn stale_data_root_descriptor_cannot_create_packs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        let old = temp.path().join("old");
        fs::create_dir(&root).unwrap();
        let fd = open_directory(&root).unwrap();
        fs::rename(&root, &old).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(scan::Scan::open_at(&root, fd.try_clone().unwrap()).is_err());
        assert!(PackStore::open_locked(&root, fd).is_err());
        assert!(!root.join("packs").exists());
        assert!(!old.join("packs").exists());
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn darwin_acl_write_grants_refuse_pack_access() {
        use std::process::Command;
        let temp = tempfile::tempdir().unwrap();
        let (store, _, _) = seed(temp.path());
        for (name, grant) in [
            ("packs", "everyone allow add_file,delete_child"),
            ("packs/index", "everyone allow write,append"),
        ] {
            let path = temp.path().join(name);
            assert!(
                Command::new("chmod")
                    .args(["+a", grant])
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            );
            let stage = tempfile::tempfile().unwrap();
            stage.write_all_at(b"next", 0).unwrap();
            assert!(
                store
                    .append(*blake3::hash(b"next").as_bytes(), 4, stage)
                    .is_err()
            );
            assert!(PackStore::open(temp.path()).is_err());
            assert!(
                Command::new("chmod")
                    .arg("-N")
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        PackStore::open(temp.path()).unwrap();
    }

    #[test]
    fn truncated_extent_is_not_opened() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _, loc) = seed(temp.path());
        OpenOptions::new()
            .write(true)
            .open(temp.path().join("packs/00000000.pack"))
            .unwrap()
            .set_len(loc.offset + loc.length - 1)
            .unwrap();
        assert!(matches!(store.open_blob(loc), Err(e) if e.kind() == io::ErrorKind::UnexpectedEof));
    }

    #[test]
    fn sequential_scan_is_bounded_nonmutating_and_detects_damage() {
        let temp = tempfile::tempdir().unwrap();
        let (store, id, loc) = seed(temp.path());
        drop(store);
        let path = temp.path().join("packs/00000000.pack");
        let before = fs::read(&path).unwrap();
        let mut scan = scan::Scan::open(temp.path()).unwrap();
        let mut found = Vec::new();
        while !scan.finished() {
            let step = scan.step(3).unwrap();
            assert!(step.bytes <= 3);
            found.extend(step.blob);
        }
        assert_eq!(found, vec![(id, loc.length)]);
        assert_eq!(fs::read(&path).unwrap(), before);
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all_at(b"X", loc.offset).unwrap();
        let damaged = fs::read(&path).unwrap();
        let mut scan = scan::Scan::open(temp.path()).unwrap();
        loop {
            if scan.step(64 * 1024).is_err() {
                break;
            }
            assert!(!scan.finished(), "corruption reported clean");
        }
        assert_eq!(fs::read(&path).unwrap(), damaged);
    }

    #[test]
    fn live_scan_ignores_in_flight_rotation_and_refuses_replaced_segments() {
        let temp = tempfile::tempdir().unwrap();
        let (store, first, _) = seed(temp.path());
        let bytes = b"record in the next segment";
        let second = *blake3::hash(bytes).as_bytes();
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(bytes, 0).unwrap();
        // Force the rotation branch without writing 256 MiB of fixtures.
        store.state.lock().unwrap().end = SEGMENT_BYTES;
        let (loc, _) = store.append(second, bytes.len() as u64, stage).unwrap();
        assert_eq!(loc.segment, 1);
        let mut captured = store.scrub_scan().unwrap();
        store.sync_pending().unwrap();
        let read_ids = |scan: &mut scan::Scan| {
            let mut ids = Vec::new();
            while !scan.finished() {
                let step = scan.step(7).unwrap();
                assert!(step.bytes <= 7);
                ids.extend(step.blob.map(|(id, _)| id));
            }
            ids
        };
        assert_eq!(read_ids(&mut captured), [first]);
        assert_eq!(read_ids(&mut store.scrub_scan().unwrap()), [first, second]);
        scan::verify(temp.path(), open_directory(temp.path()).unwrap(), |_| ()).unwrap();

        let mut captured = store.scrub_scan().unwrap();
        captured.step(7).unwrap(); // Pin the original segment before replacing its name.
        let path = temp.path().join("packs/00000000.pack");
        let old = temp.path().join("original.pack");
        fs::rename(&path, &old).unwrap();
        fs::copy(&old, &path).unwrap();
        assert!(captured.step(7).is_err());
        assert!(store.scrub_scan().is_err());
    }

    #[test]
    fn index_blocks_are_bounded_and_empty_blocks_are_rejected() {
        let file = tempfile::tempfile().unwrap();
        let row = format!("{} 0 40 1\n", "01".repeat(32));
        for body in [String::new(), row.repeat(index::BLOCK_ROWS + 1)] {
            let bytes = format!(
                "{}{}checksum {}\n",
                std::str::from_utf8(index::HEADER).unwrap(),
                body,
                blake3::hash(body.as_bytes())
            );
            file.set_len(0).unwrap();
            file.write_all_at(bytes.as_bytes(), 0).unwrap();
            assert!(
                index::IndexScan::new(file.try_clone().unwrap())
                    .unwrap()
                    .next()
                    .is_err()
            );
        }
    }

    #[test]
    fn damaged_metadata_generation_is_pinned_and_repair_rebuilds_index() {
        let temp = tempfile::tempdir().unwrap();
        let (store, id, loc) = seed(temp.path());
        store.mark_damaged(&id).unwrap();
        let ledger = temp.path().join("packs/damaged");
        let bytes = fs::read(&ledger).unwrap();
        fs::rename(&ledger, temp.path().join("old-damaged")).unwrap();
        fs::write(&ledger, &bytes).unwrap();
        let stage = tempfile::tempfile().unwrap();
        assert!(store.append(id, loc.length, stage).is_err());
        assert_eq!(fs::read(&ledger).unwrap(), bytes);
        drop(store);

        let (store, _) = PackStore::open(temp.path()).unwrap();
        let original = fs::read(temp.path().join("packs/00000000.pack")).unwrap();
        let payload = &original[loc.offset as usize..(loc.offset + loc.length) as usize];
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(payload, 0).unwrap();
        store.append(id, loc.length, stage).unwrap();
        store.sync_pending().unwrap();
        scan::verify(temp.path(), open_directory(temp.path()).unwrap(), |_| ()).unwrap();
        let mut index =
            index::IndexScan::new(File::open(temp.path().join("packs/index")).unwrap()).unwrap();
        let (found, repaired) = index.next().unwrap().unwrap();
        assert_eq!(found, id);
        assert!(repaired.offset > loc.offset);
        assert!(index.next().unwrap().is_none());
        assert_eq!(fs::read(&ledger).unwrap(), bytes);
    }

    #[test]
    fn scan_rejects_off_boundary_and_overflowing_damage_without_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let (store, id, loc) = seed(temp.path());
        drop(store);
        let path = temp.path().join("packs/00000000.pack");
        let before = fs::read(&path).unwrap();
        for offset in [loc.offset + 1, u64::MAX] {
            let ledger = Damaged::from([((loc.segment, offset), (1, id))]);
            fs::write(temp.path().join("packs/damaged"), damaged_bytes(&ledger)).unwrap();
            assert!(
                scan::verify(temp.path(), open_directory(temp.path()).unwrap(), |_| ()).is_err()
            );
            assert!(PackStore::open(temp.path()).is_err());
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn offline_verify_accepts_a_stale_complete_index_prefix_read_only_and_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let (store, first_id, _) = seed(temp.path());
        let index_path = temp.path().join("packs/index");
        let complete_old_index = fs::read(&index_path).unwrap();

        let bytes = b"durable boundary before derived index";
        let second_id = *blake3::hash(bytes).as_bytes();
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(bytes, 0).unwrap();
        let (second, _) = store.append(second_id, bytes.len() as u64, stage).unwrap();
        store.sync_pending().unwrap();
        drop(store);

        // Recreate the honest cut: the record and committed boundary are
        // durable, while the derived index is still the prior complete prefix.
        fs::write(&index_path, &complete_old_index).unwrap();
        let committed_before = fs::read(temp.path().join("packs/committed")).unwrap();
        let pack_path = temp.path().join("packs/00000000.pack");
        let pack_before = fs::read(&pack_path).unwrap();
        scan::verify(temp.path(), open_directory(temp.path()).unwrap(), |_| ()).unwrap();
        assert_eq!(fs::read(&index_path).unwrap(), complete_old_index);
        assert_eq!(
            fs::read(temp.path().join("packs/committed")).unwrap(),
            committed_before
        );
        assert_eq!(fs::read(&pack_path).unwrap(), pack_before);

        // Startup leaves the cache alone, but the next successful fence
        // rebuilds it from the committed authority.
        let (reopened, _) = PackStore::open(temp.path()).unwrap();
        let third = b"next publication repairs the cache";
        let third_id = *blake3::hash(third).as_bytes();
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(third, 0).unwrap();
        reopened
            .append(third_id, third.len() as u64, stage)
            .unwrap();
        reopened.sync_pending().unwrap();
        let rebuilt_index = fs::read(&index_path).unwrap();
        assert_ne!(rebuilt_index, complete_old_index);
        scan::verify(temp.path(), open_directory(temp.path()).unwrap(), |_| ()).unwrap();
        drop(reopened);

        // A malformed derived cache is not treated as a recoverable stale
        // prefix, and authoritative committed record damage still refuses.
        fs::write(&index_path, b"corrupt index").unwrap();
        assert!(scan::verify(temp.path(), open_directory(temp.path()).unwrap(), |_| ()).is_err());
        fs::write(&index_path, &rebuilt_index).unwrap();
        let file = OpenOptions::new().write(true).open(&pack_path).unwrap();
        file.write_all_at(b"X", second.offset).unwrap();
        drop(file);
        let corrupt_pack = fs::read(&pack_path).unwrap();
        assert!(scan::verify(temp.path(), open_directory(temp.path()).unwrap(), |_| ()).is_err());
        assert_eq!(fs::read(&index_path).unwrap(), rebuilt_index);
        assert_eq!(fs::read(&pack_path).unwrap(), corrupt_pack);
        assert_ne!(first_id, second_id);
    }

    #[test]
    fn clean_reopen_does_not_replace_index_inode() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _, _) = seed(temp.path());
        drop(store);
        let index = temp.path().join("packs/index");
        let ino = fs::metadata(&index).unwrap().ino();
        PackStore::open(temp.path()).unwrap();
        assert_eq!(fs::metadata(index).unwrap().ino(), ino);
    }
    #[test]
    fn torn_tail_is_cut_without_rewriting_the_derived_index() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (store, _) = PackStore::open(root).unwrap();
        let bytes = b"encrypted opaque bytes";
        let id = *blake3::hash(bytes).as_bytes();
        let stage = tempfile::tempfile().unwrap();
        use std::os::unix::fs::FileExt;
        stage.write_all_at(bytes, 0).unwrap();
        let (loc, _) = store.append(id, bytes.len() as u64, stage).unwrap();
        store.sync_pending().unwrap();
        assert_eq!(
            fs::metadata(root.join("packs/00000000.pack"))
                .unwrap()
                .len(),
            HEADER as u64 + bytes.len() as u64 + TRAILER as u64
        );
        drop(store);
        let mut pack = OpenOptions::new()
            .append(true)
            .open(root.join("packs/00000000.pack"))
            .unwrap();
        pack.write_all(b"S4PK torn").unwrap();
        pack.sync_all().unwrap();
        drop(pack);
        let (reopened, locations) = PackStore::open(root).unwrap();
        assert_eq!(locations.get(&id), Some(&loc));
        assert_eq!(
            fs::metadata(root.join("packs/00000000.pack"))
                .unwrap()
                .len(),
            loc.offset + loc.length + TRAILER as u64
        );
        let mut indexed = fs::read(root.join("packs/index")).unwrap();
        let last = indexed.iter().rposition(|b| *b == b'\n').unwrap();
        indexed.truncate(last);
        fs::write(root.join("packs/index"), &indexed).unwrap();
        drop(reopened);
        PackStore::open(root).unwrap();
        assert_eq!(fs::read(root.join("packs/index")).unwrap(), indexed);
    }

    #[test]
    fn rollback_refuses_to_truncate_a_committed_append() {
        use std::os::unix::fs::FileExt;

        let temp = tempfile::tempdir().unwrap();
        let (store, _) = PackStore::open(temp.path()).unwrap();
        let bytes = b"must remain committed";
        let id = *blake3::hash(bytes).as_bytes();
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(bytes, 0).unwrap();
        let (_, pending) = store.append(id, bytes.len() as u64, stage).unwrap();
        let pending = pending.unwrap();
        store.sync_pending().unwrap();
        let path = temp.path().join("packs/00000000.pack");
        let retained = fs::read(&path).unwrap();

        assert_eq!(
            store.rollback_append(pending).unwrap_err().kind(),
            io::ErrorKind::Other
        );
        assert_eq!(fs::read(&path).unwrap(), retained);
        assert!(
            store.sync_pending().is_err(),
            "stale rollback poisons store"
        );
        drop(store);

        let (_, locations) = PackStore::open(temp.path()).unwrap();
        assert!(locations.contains_key(&id));
        assert_eq!(fs::read(&path).unwrap(), retained);
    }

    #[test]
    fn concurrent_verified_append_failure_cannot_truncate_acknowledged_tail() {
        use std::os::unix::fs::FileExt;
        use std::sync::mpsc;
        use std::time::Duration;

        fn staged(bytes: &[u8]) -> (Id, File) {
            let id = *blake3::hash(bytes).as_bytes();
            let file = tempfile::tempfile().unwrap();
            file.write_all_at(bytes, 0).unwrap();
            (id, file)
        }
        fn record(id: Id, bytes: &[u8]) -> Vec<u8> {
            let mut header = [0u8; HEADER];
            header[..4].copy_from_slice(MAGIC);
            header[4..36].copy_from_slice(&id);
            header[36..40].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
            let mut hasher = blake3::Hasher::new();
            hasher.update(&header);
            hasher.update(bytes);
            [header.as_slice(), bytes, hasher.finalize().as_bytes()].concat()
        }

        let temp = tempfile::tempdir().unwrap();
        let (store, _) = PackStore::open(temp.path()).unwrap();
        let alpha = b"seed committed";
        let (alpha_id, alpha_file) = staged(alpha);
        store
            .append(alpha_id, alpha.len() as u64, alpha_file)
            .unwrap();
        store.sync_pending().unwrap();

        let bravo = b"unverified writer";
        let (bravo_id, bravo_file) = staged(bravo);
        let writer_store = store.clone();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let failed_writer = std::thread::spawn(move || {
            writer_store.append_verified(bravo_id, bravo.len() as u64, bravo_file, None, |_| {
                entered_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
                Err(io::ErrorKind::Other.into())
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();

        // This is a different shard's writer: it cannot append or group-commit
        // C until B has either passed verification or been rolled back.
        let charlie = b"acknowledged writer";
        let (charlie_id, charlie_file) = staged(charlie);
        let other_store = store.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let successful_writer = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = other_store
                .append_verified(charlie_id, charlie.len() as u64, charlie_file, None, |_| {
                    Ok(true)
                })
                .and_then(|_| other_store.sync_pending());
            done_tx.send(result).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(100)).is_err());

        resume_tx.send(()).unwrap();
        assert_eq!(
            failed_writer.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::Other
        );
        done_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        successful_writer.join().unwrap();

        let expected = [record(alpha_id, alpha), record(charlie_id, charlie)].concat();
        let pack_path = temp.path().join("packs/00000000.pack");
        assert_eq!(fs::read(&pack_path).unwrap(), expected);
        assert_eq!(fs::read(temp.path().join("packs/committed")).unwrap(), {
            let mut body = String::from("ssync-pack-committed 1\n");
            use std::fmt::Write as _;
            writeln!(body, "0 {}", expected.len()).unwrap();
            let digest = blake3::hash(body.as_bytes());
            writeln!(body, "checksum {}", digest.to_hex()).unwrap();
            body.into_bytes()
        });
        drop(store);

        let (reopened, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(locations.len(), 2);
        assert!(locations.contains_key(&alpha_id));
        assert!(!locations.contains_key(&bravo_id));
        assert!(locations.contains_key(&charlie_id));
        assert_eq!(fs::read(&pack_path).unwrap(), expected);
        drop(reopened);
        assert_eq!(fs::read(&pack_path).unwrap(), expected);
    }

    #[test]
    fn damaged_acknowledged_final_record_is_refused_and_preserved_across_restarts() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (store, _) = PackStore::open(root).unwrap();
        let bytes = b"acknowledged synthetic record";
        let id = *blake3::hash(bytes).as_bytes();
        let stage = tempfile::tempfile().unwrap();
        use std::os::unix::fs::FileExt;
        stage.write_all_at(bytes, 0).unwrap();
        store.append(id, bytes.len() as u64, stage).unwrap();
        store.sync_pending().unwrap();
        drop(store);

        let pack_path = root.join("packs/00000000.pack");
        let mut pack = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pack_path)
            .unwrap();
        pack.seek(SeekFrom::Start(HEADER as u64 + 3)).unwrap();
        pack.write_all(b"X").unwrap();
        pack.sync_all().unwrap();
        drop(pack);
        let damaged = fs::read(&pack_path).unwrap();
        assert!(PackStore::open(root).is_err());
        assert_eq!(fs::read(&pack_path).unwrap(), damaged);
        assert!(PackStore::open(root).is_err());
        assert_eq!(fs::read(&pack_path).unwrap(), damaged);
    }

    fn stage(bytes: &[u8]) -> (Id, File) {
        let id = *blake3::hash(bytes).as_bytes();
        let file = tempfile::tempfile().unwrap();
        file.write_all_at(bytes, 0).unwrap();
        (id, file)
    }

    #[test]
    fn damage_ledger_is_durable_preserves_bytes_and_repair_supersedes_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (store, id, loc) = seed(root);
        let (other, other_file) = stage(b"unrelated neighbour");
        store.append(other, 19, other_file).unwrap();
        store.sync_pending().unwrap();
        let path = root.join("packs/00000000.pack");
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .write_all_at(b"X", loc.offset)
            .unwrap();
        assert!(store.mark_damaged(&id).unwrap());
        assert_eq!(store.location(&id).unwrap(), None);
        assert!(!store.mark_damaged(&id).unwrap(), "already absent");
        let damaged = fs::read(&path).unwrap();
        drop(store);

        // Restart: committed damage that was durably recorded is skipped by
        // its ledger extent, never truncated; the neighbour stays served.
        let (store, locations) = PackStore::open(root).unwrap();
        assert!(!locations.contains_key(&id));
        assert!(locations.contains_key(&other));
        assert_eq!(fs::read(&path).unwrap(), damaged);
        let mut scan = scan::Scan::open(root).unwrap();
        while !scan.finished() {
            scan.step(64 * 1024).unwrap();
        }
        assert_eq!(scan.unrepaired().iter().collect::<Vec<_>>(), vec![&id]);

        // A repair appends a fresh record for the same id after the damage.
        let (_, repair) = stage(b"opaque pack regression");
        let fixed = store
            .append_verified(id, loc.length, repair, None, |_| Ok(true))
            .unwrap();
        store.sync_pending().unwrap();
        assert!(fixed.offset > loc.offset);
        let mut read = Vec::new();
        store
            .open_blob(fixed)
            .unwrap()
            .read_to_end(&mut read)
            .unwrap();
        assert_eq!(read, b"opaque pack regression");
        drop(store);
        let (_, locations) = PackStore::open(root).unwrap();
        assert_eq!(locations.get(&id), Some(&fixed));
        assert_eq!(
            &fs::read(&path).unwrap()[..damaged.len()],
            damaged.as_slice()
        );
        let mut scan = scan::Scan::open(root).unwrap();
        let mut seen = Vec::new();
        while !scan.finished() {
            seen.extend(scan.step(64 * 1024).unwrap().blob);
        }
        assert!(scan.unrepaired().is_empty());
        assert_eq!(seen.len(), 2, "damaged record is not counted as a blob");
    }

    #[test]
    fn unrecorded_damage_still_refuses_and_tampered_ledger_refuses() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (store, id, loc) = seed(root);
        assert!(store.mark_damaged(&id).unwrap());
        drop(store);
        let ledger = root.join("packs/damaged");
        let good = fs::read(&ledger).unwrap();
        // Checksum mismatch.
        let mut bad = good.clone();
        bad[0] ^= 1;
        fs::write(&ledger, &bad).unwrap();
        assert!(PackStore::open(root).is_err());
        assert!(scan::Scan::open(root).is_err());
        // Well-formed ledger that does not sit on a record boundary.
        let shifted = damaged_bytes(&BTreeMap::from([(
            (0, loc.offset + 1),
            (loc.length - 1, id),
        )]));
        fs::write(&ledger, &shifted).unwrap();
        let before = fs::read(root.join("packs/00000000.pack")).unwrap();
        assert!(PackStore::open(root).is_err());
        assert_eq!(fs::read(root.join("packs/00000000.pack")).unwrap(), before);
        // Ledger outside the committed boundary.
        let outside = damaged_bytes(&BTreeMap::from([((0, 4096), (10, id))]));
        fs::write(&ledger, &outside).unwrap();
        assert!(PackStore::open(root).is_err());
        assert!(scan::Scan::open(root).is_err());
        fs::write(&ledger, &good).unwrap();
        assert!(PackStore::open(root).is_ok());
    }

    #[test]
    fn append_refuses_to_leave_a_hole_after_external_truncation() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _, loc) = seed(temp.path());
        let path = temp.path().join("packs/00000000.pack");
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(loc.offset)
            .unwrap();
        let (id, file) = stage(b"next record");
        assert_eq!(
            store.append(id, 11, file).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::metadata(&path).unwrap().len(), loc.offset);
    }

    #[test]
    fn fence_syncs_only_touched_segments_and_appends_the_index_incrementally() {
        use std::os::unix::fs::FileExt;

        fn staged(bytes: &[u8]) -> (Id, File, u64) {
            let id = *blake3::hash(bytes).as_bytes();
            let file = tempfile::tempfile().unwrap();
            file.write_all_at(bytes, 0).unwrap();
            (id, file, bytes.len() as u64)
        }
        fn rows(path: &Path) -> Vec<(Id, Location)> {
            let mut scan = index::IndexScan::new(File::open(path).unwrap()).unwrap();
            let mut rows = Vec::new();
            while let Some(row) = scan.next().unwrap() {
                rows.push(row);
            }
            rows
        }
        fn committed(path: &Path) -> Vec<(u32, u64)> {
            parse_committed(&fs::read(path).unwrap())
                .unwrap()
                .into_iter()
                .collect()
        }

        let record = |bytes: &[u8]| HEADER as u64 + bytes.len() as u64 + TRAILER as u64;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (store, _) = PackStore::open(root).unwrap();
        let index = root.join("packs/index");
        let boundary = root.join("packs/committed");
        let (id_a, file_a, len_a) = staged(b"segment zero record");
        store.append(id_a, len_a, file_a).unwrap();
        // Pretend segment 0 is nearly full instead of writing 256 MiB.
        {
            let mut state = store.state.lock().unwrap();
            assert_eq!(
                (state.active, state.end),
                (0, record(b"segment zero record"))
            );
            state.end = SEGMENT_BYTES - 10;
        }
        let (id_b, file_b, len_b) = staged(b"segment one first");
        let (loc_b, _) = store.append(id_b, len_b, file_b).unwrap();
        assert_eq!(loc_b.segment, 1, "record rotated to a new segment");
        let (id_c, file_c, len_c) = staged(b"segment one second");
        let (loc_c, _) = store.append(id_c, len_c, file_c).unwrap();
        assert_eq!(loc_c.segment, 1);
        assert!(root.join("packs/00000001.pack").is_file());
        let seg_zero = record(b"segment zero record");
        let seg_one = record(b"segment one first") + record(b"segment one second");

        // One fence across the rotation: both changed segments are synced,
        // one boundary is published, and the index is written once.
        store.sync_pending().unwrap();
        let (fences, data, published, rewrites, appends, bytes) = store.fence_stats();
        assert_eq!(
            (fences, data, published, rewrites, appends),
            (1, 2, 1, 1, 0)
        );
        assert_eq!(bytes, fs::metadata(&index).unwrap().len());
        assert_eq!(committed(&boundary), vec![(0, seg_zero), (1, seg_one)]);
        let first = rows(&index);
        assert_eq!(
            first.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![id_a, id_b, id_c]
        );
        let after_rewrite = fs::metadata(&index).unwrap().len();

        // Steady state: the next fence touches only segment 1 and appends
        // exactly one row plus its checksum line to the index.
        let (id_d, file_d, len_d) = staged(b"segment one third!");
        let (loc_d, _) = store.append(id_d, len_d, file_d).unwrap();
        store.sync_pending().unwrap();
        let (fences, data, published, rewrites, appends, bytes) = store.fence_stats();
        assert_eq!(
            (fences, data, published, rewrites, appends),
            (2, 3, 2, 1, 1)
        );
        let appended = bytes - after_rewrite;
        let row = format!(
            "{} {} {} {}\n",
            hex::encode(id_d),
            loc_d.segment,
            loc_d.offset,
            loc_d.length
        );
        let expected = row.len() as u64
            + format!("checksum {}\n", blake3::hash(row.as_bytes()).to_hex()).len() as u64;
        assert_eq!(appended, expected);
        assert_eq!(
            fs::metadata(&index).unwrap().len(),
            after_rewrite + appended
        );
        let second = rows(&index);
        assert_eq!(second.len(), 4);
        assert_eq!(second[3], (id_d, loc_d));
        drop(store);

        // A crash mid-append leaves a torn block. Startup does not read or
        // rewrite the index; the first fence after restart replaces it once
        // from authority, then appends resume.
        OpenOptions::new()
            .append(true)
            .open(&index)
            .unwrap()
            .write_all(b"torn partial row without a newline")
            .unwrap();
        let torn = fs::metadata(&index).unwrap().len();
        let (store, locations) = PackStore::open(root).unwrap();
        assert_eq!(locations.len(), 4);
        assert_eq!(
            fs::metadata(&index).unwrap().len(),
            torn,
            "reopen leaves the index alone"
        );
        let mut scan = index::IndexScan::new(File::open(&index).unwrap()).unwrap();
        for expected in &second {
            assert_eq!(scan.next().unwrap(), Some(*expected));
        }
        assert!(scan.next().is_err(), "torn tail is reported, never skipped");
        let (id_e, file_e, len_e) = staged(b"after restart!!");
        store.append(id_e, len_e, file_e).unwrap();
        store.sync_pending().unwrap();
        let (fences, _, _, rewrites, appends, _) = store.fence_stats();
        assert_eq!(
            (fences, rewrites, appends),
            (1, 1, 0),
            "first fence after open rewrites"
        );
        let repaired = rows(&index);
        assert_eq!(repaired.len(), 5);
        assert_eq!(repaired[4].0, id_e);
        let (id_f, file_f, len_f) = staged(b"and then appends");
        store.append(id_f, len_f, file_f).unwrap();
        store.sync_pending().unwrap();
        assert_eq!(store.fence_stats().3, 1);
        assert_eq!(store.fence_stats().4, 1);
        assert_eq!(rows(&index).len(), 6);
        drop(store);
        let (reopened, locations) = PackStore::open(root).unwrap();
        assert_eq!(locations.len(), 6);
        assert_eq!(
            committed(&boundary),
            vec![
                (0, seg_zero),
                (
                    1,
                    seg_one
                        + record(b"segment one third!")
                        + record(b"after restart!!")
                        + record(b"and then appends")
                )
            ]
        );
        drop(reopened);
    }

    #[test]
    fn index_reader_verifies_blocks_and_reports_torn_or_corrupt_ones() {
        let row = |n: u8, segment: u32, offset: u64| {
            (
                [n; 32],
                Location {
                    segment,
                    offset,
                    length: n as u64 + 1,
                },
            )
        };
        let all = vec![
            row(1, 0, 40),
            row(2, 0, 94),
            row(3, 0, 148),
            row(4, 1, 40),
            row(5, 1, 94),
        ];
        let mut file = Vec::new();
        file.extend_from_slice(index::HEADER);
        // Two blocks, as two fences would write them.
        write_blocks(&mut file, all.iter().take(3).copied()).unwrap();
        write_blocks(&mut file, all.iter().skip(3).copied()).unwrap();
        let read = |bytes: &[u8]| -> anyhow::Result<Vec<(Id, Location)>> {
            let mut scan = index::IndexScan::new(File::open(write_temp(bytes)).unwrap())?;
            let mut rows = Vec::new();
            while let Some(row) = scan.next()? {
                rows.push(row);
            }
            Ok(rows)
        };
        fn write_temp(bytes: &[u8]) -> PathBuf {
            let dir = tempfile::tempdir().unwrap().keep();
            let path = dir.join("index");
            fs::write(&path, bytes).unwrap();
            path
        }
        assert_eq!(read(&file).unwrap(), all);
        // Torn tail inside the second block: the first block stays readable,
        // then the damage is reported instead of a clean end.
        let torn = &file[..file.len() - 30];
        let mut scan = index::IndexScan::new(File::open(write_temp(torn)).unwrap()).unwrap();
        for expected in &all[..3] {
            assert_eq!(scan.next().unwrap(), Some(*expected));
        }
        assert!(scan.next().is_err());
        // A wrong checksum in the first block fails before any row is handed out.
        let mut corrupt = file.clone();
        let at = corrupt
            .iter()
            .position(|b| *b == b'\n')
            .map(|p| p + 1)
            .unwrap();
        corrupt[at + 70] = b'0';
        assert!(read(&corrupt).is_err());
        // Older or unknown headers are refused, not guessed at.
        let mut old = b"ssync-pack-index 1\n".to_vec();
        old.extend_from_slice(&file[index::HEADER.len()..]);
        assert!(read(&old).is_err());
        // Blocks are bounded: a long run of rows is split for the reader.
        let many: Vec<_> = (0..index::BLOCK_ROWS as u64 * 2 + 7)
            .map(|n| row(1, 0, 40 + 74 * n))
            .collect();
        let mut big = Vec::new();
        big.extend_from_slice(index::HEADER);
        write_blocks(&mut big, many.iter().copied()).unwrap();
        assert_eq!(read(&big).unwrap(), many);
        // header, rows, and one checksum line per block (1024 + 1024 + 7).
        assert_eq!(
            big.iter().filter(|b| **b == b'\n').count(),
            many.len() + 3 + 1
        );
    }

    #[test]
    fn hidden_unrelated_pack_files_are_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("packs")).unwrap();
        fs::write(root.join("packs/.operator-note"), b"preserve me").unwrap();
        PackStore::open(root).unwrap();
        assert_eq!(
            fs::read(root.join("packs/.operator-note")).unwrap(),
            b"preserve me"
        );
    }

    #[test]
    fn failed_partial_append_is_rolled_back_before_store_can_continue() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _) = PackStore::open(temp.path()).unwrap();
        let bytes = b"payload";
        let id = *blake3::hash(bytes).as_bytes();
        let short = tempfile::tempfile().unwrap();
        use std::os::unix::fs::FileExt;
        short.write_all_at(b"bad", 0).unwrap();
        assert!(store.append(id, bytes.len() as u64, short).is_err());
        assert_eq!(
            fs::metadata(temp.path().join("packs/00000000.pack"))
                .unwrap()
                .len(),
            0
        );
        let complete = tempfile::tempfile().unwrap();
        complete.write_all_at(bytes, 0).unwrap();
        store.append(id, bytes.len() as u64, complete).unwrap();
        store.sync_pending().unwrap();
        assert_eq!(PackStore::open(temp.path()).unwrap().1.len(), 1);
    }

    #[test]
    fn failed_installed_readback_rollback_prevents_commit_by_later_append() {
        use std::os::unix::fs::FileExt;
        let temp = tempfile::tempdir().unwrap();
        let (store, _) = PackStore::open(temp.path()).unwrap();

        let bytes_a = b"alpha-committed";
        let id_a = *blake3::hash(bytes_a).as_bytes();
        let stage_a = tempfile::tempfile().unwrap();
        stage_a.write_all_at(bytes_a, 0).unwrap();
        store.append(id_a, bytes_a.len() as u64, stage_a).unwrap();
        store.sync_pending().unwrap();
        let committed_len = fs::metadata(temp.path().join("packs/00000000.pack"))
            .unwrap()
            .len();

        let bytes_b = b"bravo-failed-readback";
        let id_b = *blake3::hash(bytes_b).as_bytes();
        let stage_b = tempfile::tempfile().unwrap();
        stage_b.write_all_at(bytes_b, 0).unwrap();
        let (_, pending_b) = store.append(id_b, bytes_b.len() as u64, stage_b).unwrap();
        let pending_b = pending_b.expect("new append returns pending token");
        assert!(store.has_pending().unwrap());

        // Simulate failed installed readback: roll back before sync_pending.
        store.rollback_append(pending_b).unwrap();
        assert!(!store.has_pending().unwrap());
        assert_eq!(store.location(&id_b).unwrap(), None);
        assert_eq!(
            fs::metadata(temp.path().join("packs/00000000.pack"))
                .unwrap()
                .len(),
            committed_len
        );

        // Another request appends and commits an unrelated blob C.
        let bytes_c = b"charlie";
        let id_c = *blake3::hash(bytes_c).as_bytes();
        let stage_c = tempfile::tempfile().unwrap();
        stage_c.write_all_at(bytes_c, 0).unwrap();
        store.append(id_c, bytes_c.len() as u64, stage_c).unwrap();
        store.sync_pending().unwrap();
        assert_eq!(store.location(&id_b).unwrap(), None);
        assert!(store.location(&id_c).unwrap().is_some());
        drop(store);

        // Restart: only A and C are present; B is absent and can be retried.
        let (reopened, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(locations.len(), 2);
        assert!(locations.contains_key(&id_a));
        assert!(!locations.contains_key(&id_b));
        assert!(locations.contains_key(&id_c));

        let retry_b = tempfile::tempfile().unwrap();
        retry_b.write_all_at(bytes_b, 0).unwrap();
        reopened
            .append(id_b, bytes_b.len() as u64, retry_b)
            .unwrap();
        reopened.sync_pending().unwrap();
        drop(reopened);

        let (_, final_locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(final_locations.len(), 3);
        assert!(final_locations.contains_key(&id_b));
    }

    #[test]
    fn single_put_index_compacts_geometrically_and_shrinks_file() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _) = PackStore::open(temp.path()).unwrap();
        let index_path = temp.path().join("packs/index");
        let mut max_len_before_compact = 0u64;
        // 257 single-PUT fences: first fence rewrites (1 block), fences 2..=256
        // append 255 1-row blocks (reaching 256 blocks), and fence 257 triggers
        // geometric compaction back into 1 block.
        for i in 0u32..257 {
            let body = format!("single-put-compaction-{i:04}");
            let id = *blake3::hash(body.as_bytes()).as_bytes();
            let stage = tempfile::tempfile().unwrap();
            stage.write_all_at(body.as_bytes(), 0).unwrap();
            store.append(id, body.len() as u64, stage).unwrap();
            store.sync_pending().unwrap();
            if i == 255 {
                max_len_before_compact = fs::metadata(&index_path).unwrap().len();
            }
        }
        let after_compact = fs::metadata(&index_path).unwrap().len();
        assert!(
            after_compact < max_len_before_compact * 3 / 4,
            "expected geometric compaction to shrink index ({after_compact} vs {max_len_before_compact})"
        );
        let (_, _, _, rewrites, appends, _) = store.fence_stats();
        assert_eq!(rewrites, 2, "startup rewrite + one geometric compaction");
        assert_eq!(appends, 255);
        assert_eq!(store.state.lock().unwrap().index_blocks, 1);
        scan::verify(temp.path(), open_directory(temp.path()).unwrap(), |_| ()).unwrap();
    }

    #[test]
    fn damage_ledger_v2_appends_o1_and_upgrades_v1() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _) = PackStore::open(temp.path()).unwrap();
        let mut ids = Vec::new();
        for i in 0u32..4 {
            let body = format!("damage-v2-blob-{i}");
            let id = *blake3::hash(body.as_bytes()).as_bytes();
            let stage = tempfile::tempfile().unwrap();
            stage.write_all_at(body.as_bytes(), 0).unwrap();
            store.append(id, body.len() as u64, stage).unwrap();
            ids.push(id);
        }
        store.sync_pending().unwrap();
        let damaged_path = temp.path().join("packs/damaged");

        // First mark creates the v2 ledger via atomic publish.
        assert!(store.mark_damaged(&ids[0]).unwrap());
        let meta1 = fs::metadata(&damaged_path).unwrap();
        let bytes1 = fs::read(&damaged_path).unwrap();
        assert!(bytes1.starts_with(DAMAGED_V2_HEADER_LINE));

        // Second mark appends O(1) in place (same inode, bounded growth).
        assert!(store.mark_damaged(&ids[1]).unwrap());
        let meta2 = fs::metadata(&damaged_path).unwrap();
        assert_eq!(meta1.ino(), meta2.ino(), "steady-state append keeps inode");
        assert!(
            meta2.len() > meta1.len() && meta2.len() - meta1.len() < 200,
            "O(1) single-row block append"
        );
        drop(store);

        // Restart recognizes v2 cleanly and continues O(1) appending.
        let (reopened, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(locations.len(), 2);
        assert!(!reopened.state.lock().unwrap().damaged_rebuild);
        assert!(reopened.mark_damaged(&ids[2]).unwrap());
        let meta3 = fs::metadata(&damaged_path).unwrap();
        assert_eq!(meta2.ino(), meta3.ino());
        let parsed = parse_damaged(&fs::read(&damaged_path).unwrap()).unwrap();
        assert_eq!(parsed.len(), 3);

        // A torn tail in v2 (a crash mid-block) is a cut point, never
        // corruption: a read-only parse verifies the complete blocks alone
        // and a start truncates the file to exactly their length.
        let whole = fs::read(&damaged_path).unwrap();
        let mut torn = whole.clone();
        torn.truncate(torn.len() - 10);
        let (complete, verified) = parse_damaged_prefix(&torn).unwrap();
        assert_eq!(complete.len(), 2, "the torn last block names nothing");
        assert!(verified < torn.len() as u64 && verified > 0);
        drop(reopened);
        fs::write(&damaged_path, &torn).unwrap();
        let (reopened, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(
            locations.len(),
            2,
            "the torn block's mark was never acknowledged"
        );
        assert_eq!(fs::read(&damaged_path).unwrap().len() as u64, verified);
        assert_eq!(reopened.state.lock().unwrap().damaged_len, verified);
        assert!(!reopened.state.lock().unwrap().damaged_rebuild);

        // Legacy v1 ledger remains readable and upgrades on next mark.
        let mut v1_body = format!("{DAMAGED_HEADER}\n");
        for ((seg, off), (len, id)) in &parsed {
            use std::fmt::Write as _;
            writeln!(&mut v1_body, "{seg} {off} {len} {}", hex::encode(id)).unwrap();
        }
        drop(reopened);
        fs::write(&damaged_path, checked_bytes(v1_body)).unwrap();
        let (upgraded, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(locations.len(), 1);
        assert!(upgraded.state.lock().unwrap().damaged_rebuild);
        assert!(upgraded.mark_damaged(&ids[3]).unwrap());
        let upgraded_bytes = fs::read(&damaged_path).unwrap();
        assert!(upgraded_bytes.starts_with(DAMAGED_V2_HEADER_LINE));
        assert_eq!(parse_damaged(&upgraded_bytes).unwrap().len(), 4);
    }

    fn seed_four(root: &Path) -> (std::sync::Arc<PackStore>, Vec<Id>, Vec<Location>) {
        let (store, _) = PackStore::open(root).unwrap();
        let mut ids = Vec::new();
        let mut places = Vec::new();
        for i in 0u32..4 {
            let body = format!("damage-ledger-blob-{i}");
            let (id, file) = stage(body.as_bytes());
            let (loc, _) = store.append(id, body.len() as u64, file).unwrap();
            ids.push(id);
            places.push(loc);
        }
        store.sync_pending().unwrap();
        (store, ids, places)
    }

    /// Independent probe 1 of gate 9: a short `pwrite` of the next ledger
    /// block followed by `EDQUOT` left a torn tail that every later mark,
    /// offline verify and start refused for good. The partial block is now
    /// cut back to the verified boundary before the error is returned, so the
    /// ledger is exactly what it was, the store stays usable, and the next
    /// mark (the finding retries it) appends after verified bytes.
    #[test]
    fn short_write_then_quota_error_on_the_damage_ledger_is_cut_back_and_marking_continues() {
        use std::os::unix::fs::FileExt;
        let temp = tempfile::tempdir().unwrap();
        let (store, ids, _) = seed_four(temp.path());
        let ledger = temp.path().join("packs/damaged");
        assert!(store.mark_damaged(&ids[0]).unwrap());
        let complete = fs::read(&ledger).unwrap();
        let inode = fs::metadata(&ledger).unwrap().ino();

        // The filesystem takes 13 bytes of the next block, then fails.
        let mut taken = false;
        let _hook = install_damage_write_hook(Box::new(move |file, rest, offset| {
            if taken {
                return Some(Err(io::ErrorKind::QuotaExceeded.into()));
            }
            taken = true;
            Some(file.write_at(&rest[..13], offset))
        }));
        assert_eq!(
            store.mark_damaged(&ids[1]).unwrap_err().kind(),
            io::ErrorKind::QuotaExceeded
        );
        drop(_hook);
        assert_eq!(fs::read(&ledger).unwrap(), complete, "torn bytes cut back");
        assert_eq!(fs::metadata(&ledger).unwrap().ino(), inode);
        {
            let state = store.state.lock().unwrap();
            assert!(!state.poisoned);
            assert_eq!(state.damaged.len(), 1);
            assert_eq!(state.damaged_len, complete.len() as u64);
        }
        assert!(
            store.location(&ids[1]).unwrap().is_some(),
            "a failed mark leaves the finding to retry"
        );
        // A short write that then completes is one whole block, as before.
        let mut taken = false;
        let _hook = install_damage_write_hook(Box::new(move |file, rest, offset| {
            if taken {
                return None;
            }
            taken = true;
            Some(file.write_at(&rest[..13], offset))
        }));
        assert!(store.mark_damaged(&ids[1]).unwrap());
        drop(_hook);
        let appended = fs::read(&ledger).unwrap();
        assert_eq!(parse_damaged(&appended).unwrap().len(), 2);
        assert_eq!(fs::metadata(&ledger).unwrap().ino(), inode);
        drop(store);

        let (store, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(locations.len(), 2);
        assert!(store.mark_damaged(&ids[2]).unwrap());
        drop(store);
        // The ledger scans whole: every block complete, nothing torn.
        assert_eq!(
            scan_unrepaired(temp.path()).unwrap(),
            [ids[0], ids[1], ids[2]].into_iter().collect()
        );
        assert_eq!(parse_damaged(&fs::read(&ledger).unwrap()).unwrap().len(), 3);
    }

    /// The offline scan without its repair check: `Err` on a torn or corrupt
    /// ledger, otherwise the ids still waiting for repair.
    fn scan_unrepaired(root: &std::path::Path) -> anyhow::Result<std::collections::BTreeSet<Id>> {
        let mut scan = scan::Scan::open_at(root, open_directory(root).unwrap())?;
        scan.validate_slice()?;
        while !scan.finished() {
            scan.step_in_slice(64 * 1024)?;
        }
        scan.validate_slice()?;
        Ok(scan.unrepaired().clone())
    }

    /// A crash between the bytes of an in-place block and its completion
    /// leaves the same torn tail. A read-only scan verifies the complete
    /// blocks alone; a start cuts the tail under namespace validation and
    /// keeps appending in place. A complete block whose checksum fails is
    /// corruption, never a tear: both refuse and nothing is cut.
    #[test]
    fn torn_damage_ledger_tail_from_a_crash_is_cut_at_start_and_corruption_still_refuses() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (store, ids, places) = seed_four(root);
        assert!(store.mark_damaged(&ids[0]).unwrap());
        let ledger = root.join("packs/damaged");
        let complete = fs::read(&ledger).unwrap();
        drop(store);

        // 13 bytes of the next block: no newline.
        OpenOptions::new()
            .append(true)
            .open(&ledger)
            .unwrap()
            .write_all(b"0 137 25 4e95")
            .unwrap();
        assert_eq!(
            parse_damaged_prefix(&fs::read(&ledger).unwrap()).unwrap().1,
            complete.len() as u64,
            "the verified length stops at the last complete block"
        );
        // A read-only scan verifies the complete blocks alone and never
        // trips over the torn tail.
        assert_eq!(
            scan_unrepaired(root).unwrap(),
            [ids[0]].into_iter().collect()
        );
        let (store, locations) = PackStore::open(root).unwrap();
        assert_eq!(locations.len(), 3);
        assert_eq!(fs::read(&ledger).unwrap(), complete, "tail cut at start");
        assert_eq!(
            store.state.lock().unwrap().damaged_len,
            complete.len() as u64
        );
        assert!(store.mark_damaged(&ids[1]).unwrap());
        let two = fs::read(&ledger).unwrap();
        assert_eq!(parse_damaged(&two).unwrap().len(), 2);
        drop(store);

        // A complete row without its checksum line: the same unfinished block.
        let next = damaged_v2_row_block(
            places[2].segment,
            places[2].offset,
            places[2].length,
            &ids[2],
        );
        let row_only = &next[..next.iter().position(|b| *b == b'\n').unwrap() + 1];
        OpenOptions::new()
            .append(true)
            .open(&ledger)
            .unwrap()
            .write_all(row_only)
            .unwrap();
        scan::Scan::open(root).unwrap();
        let (store, locations) = PackStore::open(root).unwrap();
        assert_eq!(locations.len(), 2);
        assert_eq!(fs::read(&ledger).unwrap(), two, "row without checksum cut");
        assert!(store.mark_damaged(&ids[2]).unwrap());
        let three = fs::read(&ledger).unwrap();
        drop(store);

        // The last block, complete but wrong, is not a tear.
        let mut corrupt = three.clone();
        let last = corrupt.iter().rposition(|b| *b == b'\n').unwrap();
        corrupt[last - 1] = if corrupt[last - 1] == b'0' {
            b'1'
        } else {
            b'0'
        };
        fs::write(&ledger, &corrupt).unwrap();
        assert!(PackStore::open(root).is_err());
        assert!(scan::Scan::open(root).is_err());
        assert_eq!(fs::read(&ledger).unwrap(), corrupt, "corruption is not cut");
        fs::write(&ledger, &three).unwrap();
        assert_eq!(PackStore::open(root).unwrap().1.len(), 1);
        assert_eq!(
            scan_unrepaired(root).unwrap(),
            [ids[0], ids[1], ids[2]].into_iter().collect()
        );
    }

    /// The mark writes through the pinned generation only: a ledger replaced
    /// by a copy with the same bytes is refused before any byte is appended.
    #[test]
    fn damage_mark_refuses_a_replaced_ledger_before_writing() {
        let temp = tempfile::tempdir().unwrap();
        let (store, ids, _) = seed_four(temp.path());
        assert!(store.mark_damaged(&ids[0]).unwrap());
        let ledger = temp.path().join("packs/damaged");
        let before = fs::read(&ledger).unwrap();
        let old = temp.path().join("old-damaged");
        fs::rename(&ledger, &old).unwrap();
        fs::copy(&old, &ledger).unwrap(); // same bytes, different inode
        assert!(store.mark_damaged(&ids[1]).is_err());
        assert_eq!(fs::read(&ledger).unwrap(), before, "nothing appended");
        assert_eq!(fs::read(&old).unwrap(), before);
        assert!(store.location(&ids[1]).unwrap().is_some());
        assert_eq!(store.state.lock().unwrap().damaged.len(), 1);
    }

    /// Gate 9 SHOULDFIX-3 (probe 2): a batch validated its namespace once and
    /// then wrote every frame without looking again, so a segment bind-mounted
    /// mid-batch took a whole batch of uncommitted bytes before the fence
    /// refused. Unvalidated appends now revalidate on a stride.
    #[test]
    fn unvalidated_appends_revalidate_the_pack_namespace_on_a_stride() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _) = PackStore::open(temp.path()).unwrap();
        store.validate_write_namespace_ready().unwrap();
        let mut next = 0u32;
        let mut append_unvalidated = |store: &PackStore| {
            next += 1;
            let body = format!("stride-{next}");
            let (id, file) = stage(body.as_bytes());
            store.append_verified_in_turn(id, body.len() as u64, file, None, false, |loc| {
                store.verify_installed(loc, &id)
            })
        };
        for _ in 0..NAMESPACE_STRIDE {
            append_unvalidated(&store).unwrap();
        }
        assert_eq!(store.state.lock().unwrap().unvalidated, NAMESPACE_STRIDE);
        store.sync_pending().unwrap();
        // The boundary sidecar replaced by a copy: same bytes, other inode.
        let packs = temp.path().join("packs");
        let leaf = packs.join("committed");
        let saved = packs.join(".saved-sidecar");
        fs::rename(&leaf, &saved).unwrap();
        fs::copy(&saved, &leaf).unwrap();
        let pack = packs.join("00000000.pack");
        let before = fs::read(&pack).unwrap();
        // The next unvalidated append opens a new stride: it refuses before
        // writing a byte.
        assert!(append_unvalidated(&store).is_err());
        assert_eq!(fs::read(&pack).unwrap(), before);
        assert_eq!(
            store.state.lock().unwrap().unvalidated,
            NAMESPACE_STRIDE,
            "a failed validation keeps revalidating"
        );
        // With the pinned generation back under the name, appends resume.
        fs::remove_file(&leaf).unwrap();
        fs::rename(&saved, &leaf).unwrap();
        append_unvalidated(&store).unwrap();
        // An explicit validation restarts the stride.
        store.validate_write_namespace_ready().unwrap();
        assert_eq!(store.state.lock().unwrap().unvalidated, 0);
        for _ in 0..NAMESPACE_STRIDE {
            append_unvalidated(&store).unwrap();
        }
        assert_eq!(store.state.lock().unwrap().unvalidated, NAMESPACE_STRIDE);
        store.sync_pending().unwrap();
        assert_eq!(
            store.fence_stats().3,
            1,
            "one index rewrite for the whole sequence"
        );
    }

    #[test]
    fn pending_reservations_are_deduplicated_per_batch() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _) = PackStore::open(temp.path()).unwrap();
        let bodies = crate::space::Bodies::default();
        let res = Arc::new(bodies.reserve(1024, None).unwrap());
        for i in 0u32..8 {
            let body = format!("dedup-res-{i}");
            let id = *blake3::hash(body.as_bytes()).as_bytes();
            let stage = tempfile::tempfile().unwrap();
            stage.write_all_at(body.as_bytes(), 0).unwrap();
            store
                .append_verified(id, body.len() as u64, stage, Some(res.clone()), |loc| {
                    store.verify_installed(loc, &id)
                })
                .unwrap();
        }
        assert_eq!(store.state.lock().unwrap().pending_reservations.len(), 1);
        store.sync_pending().unwrap();
        assert_eq!(store.state.lock().unwrap().pending_reservations.len(), 0);
    }

    #[test]
    fn append_prepares_record_outside_append_gate() {
        use std::sync::mpsc;
        use std::time::Duration;

        const WAIT: Duration = Duration::from_secs(10);

        struct SignallingReader<'a> {
            bytes: &'a [u8],
            started: Option<mpsc::Sender<()>>,
            resume: mpsc::Receiver<()>,
        }

        impl Read for SignallingReader<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if let Some(tx) = self.started.take() {
                    let _ = tx.send(());
                    self.resume
                        .recv_timeout(WAIT)
                        .map_err(|_| io::ErrorKind::TimedOut)?;
                }
                self.bytes.read(out)
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let (store, _) = PackStore::open(temp.path()).unwrap();
        let body = b"prepared outside append gate";
        let id = *blake3::hash(body).as_bytes();
        let (started_tx, started_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();

        let gate = store.append_gate.lock().unwrap();
        let worker_store = store.clone();
        let worker = std::thread::spawn(move || {
            let reader = SignallingReader {
                bytes: body,
                started: Some(started_tx),
                resume: resume_rx,
            };
            worker_store.append_verified(id, body.len() as u64, reader, None, |loc| {
                worker_store.verify_installed(loc, &id)
            })
        });
        // Only this thread touches the gate. If the read moved back under it,
        // the worker never starts reading and this times out; the unwind then
        // releases the gate, so the failure is bounded instead of a hang.
        started_rx
            .recv_timeout(WAIT)
            .expect("source was not read while append_gate was held");
        resume_tx.send(()).unwrap();
        drop(gate);

        let loc = worker.join().unwrap().unwrap();
        assert_eq!(loc.length, body.len() as u64);
        store.sync_pending().unwrap();
        assert!(store.verify_installed(loc, &id).unwrap());
    }

    #[test]
    fn bad_source_yields_to_duplicate_and_poison_and_writes_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let (store, _) = PackStore::open(temp.path()).unwrap();
        let body = b"good staged payload";
        let bad = b"bad! staged payload";
        let id = *blake3::hash(body).as_bytes();
        let append = |source: &[u8]| {
            store.append_verified(id, body.len() as u64, source, None, |loc| {
                store.verify_installed(loc, &id)
            })
        };
        let pack = temp.path().join("packs/00000000.pack");

        for source in [&bad[..], &body[..4]] {
            let kind = append(source).unwrap_err().kind();
            if source.len() == body.len() {
                assert_eq!(kind, io::ErrorKind::InvalidData);
            } else {
                assert_eq!(kind, io::ErrorKind::UnexpectedEof);
            }
            let state = store.state.lock().unwrap();
            assert!(!state.poisoned && state.end == 0 && state.locations.is_empty());
            drop(state);
            assert_eq!(fs::metadata(&pack).unwrap().len(), 0);
        }

        let loc = append(body).unwrap();
        let end = store.state.lock().unwrap().end;
        // An id already present answers with its location, whatever the source.
        assert_eq!(append(bad).unwrap(), loc);
        assert_eq!(store.state.lock().unwrap().end, end);
        assert_eq!(fs::metadata(&pack).unwrap().len(), end);

        // A poisoned store reports itself, not the source.
        store.state.lock().unwrap().poisoned = true;
        assert_eq!(append(bad).unwrap_err().kind(), io::ErrorKind::Other);
    }

    /// The record side of the torn-write cut: a positional write that leaves a
    /// real 13-byte record prefix and then reports an ordinary interrupted
    /// write rolls back to the acknowledged end. The old length is restored,
    /// the acknowledged bytes are retained, and the retry (a caller retries an
    /// ordinary EINTR) syncs and reopens on exact bytes.
    #[test]
    fn short_write_then_interrupted_error_on_a_record_is_cut_back_and_the_retry_reopens_exact_bytes(
    ) {
        let temp = tempfile::tempdir().unwrap();
        let (store, _) = PackStore::open(temp.path()).unwrap();
        let pack = temp.path().join("packs/00000000.pack");
        let acked = b"acknowledged pack record";
        let acked_id = *blake3::hash(acked).as_bytes();
        let stage = tempfile::tempfile().unwrap();
        stage.write_all_at(acked, 0).unwrap();
        let (acked_loc, _) = store.append(acked_id, acked.len() as u64, stage).unwrap();
        store.sync_pending().unwrap();
        let good = fs::read(&pack).unwrap();

        let body = b"interrupted then retried record";
        let id = *blake3::hash(body).as_bytes();
        let staged = || {
            let file = tempfile::tempfile().unwrap();
            file.write_all_at(body, 0).unwrap();
            file
        };

        // The filesystem takes 13 bytes of the record, then the write is
        // interrupted.
        let mut taken = false;
        let _hook = install_damage_write_hook(Box::new(move |file, rest, offset| {
            if taken {
                return Some(Err(io::ErrorKind::Interrupted.into()));
            }
            taken = true;
            Some(file.write_at(&rest[..13], offset))
        }));
        let error = store.append(id, body.len() as u64, staged()).unwrap_err();
        drop(_hook);
        assert_eq!(error.kind(), io::ErrorKind::Interrupted, "ordinary EINTR");

        assert_eq!(
            fs::read(&pack).unwrap(),
            good,
            "the torn record prefix is cut back to the acknowledged end"
        );
        assert_eq!(
            fs::metadata(&pack).unwrap().len(),
            good.len() as u64,
            "the write-error rollback restored the old length"
        );
        {
            let state = store.state.lock().unwrap();
            assert!(!state.poisoned);
            assert_eq!(state.end, good.len() as u64);
            assert!(state.locations.get(&id).is_none());
        }
        assert!(
            store.verify_installed(acked_loc, &acked_id).unwrap(),
            "acknowledged data retained"
        );

        let (loc, _) = store.append(id, body.len() as u64, staged()).unwrap();
        store.sync_pending().unwrap();
        drop(store);

        let (store, locations) = PackStore::open(temp.path()).unwrap();
        assert_eq!(locations.len(), 2);
        assert_eq!(locations[&acked_id], acked_loc);
        assert_eq!(locations[&id], loc);
        assert!(store.verify_installed(loc, &id).unwrap());
        let mut expect = prepare_record(acked_id, acked.len() as u64, &acked[..]).unwrap();
        expect.extend_from_slice(&prepare_record(id, body.len() as u64, &body[..]).unwrap());
        assert_eq!(fs::read(&pack).unwrap(), expect, "reopen is on exact bytes");
    }
}
