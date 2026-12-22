//! Journal framing (versions 1 and 3); unsigned, big-endian integers.
//! `SSJ1 | body_len:u32 | type:u8 | guard | body | checksum:32`.
//! Guard is `body_len / 256` zero bytes (integer division). The body starts
//! with `journal_id:16 | locator:8 [| wide_offset:u64]` (docs/DEPLOY.md).
//! Type 0 adds `format:u32`,
//! type 1 `seq:u64 | device_len:u8 | device | record_id:16 | payload`,
//! type 2 `version:u64 | ETag:32 | payload`. ETag is the raw BLAKE3 digest.
//! Checksum is keyed BLAKE3 of `locator:8 | type:u8 | body`, key = id twice.
//! The repeated locator lets us reject a *recognizable* misplaced frame,
//! rather than mistake it for a torn write. No inode, pathname or clock input.

use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufReader, Read},
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
    sync::Arc,
};

mod search;
#[cfg(test)]
mod tests;

const MARK: &[u8; 4] = b"SSJ1";
pub(crate) const PREFIX: usize = 9;
const LOCATOR: usize = 24;
const TAG: usize = 32;
pub(crate) const HEADER: u8 = 0;
pub(crate) const LOG: u8 = 1;
pub(crate) const VAULT: u8 = 2;
pub(crate) type Id = [u8; 16];
pub(crate) const MAX_RECORD: usize = 1 << 23;
pub(crate) const MAX_VAULT: usize = 1 << 20;
const MAX_BODY: usize = LOCATOR + 8 /* wide offset */ + 8 + 1 + 64 + 16 + MAX_RECORD;
// A format-1 positional offset is a nonnegative off_t, never 0xff...... .
// This discriminant and length are INSIDE the body digest, not guard bytes.
const FRAMED: &[u8; 4] = b"\xffLEN";
fn wide_offset(off: u64) -> usize {
    if off >= u8::MAX as u64 { 8 } else { 0 }
}
const fn guard(len: usize) -> usize {
    len / 256
}
const MAX_FRAME: usize = PREFIX + guard(MAX_BODY) + MAX_BODY + TAG;

fn number(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().unwrap())
}
fn digest(id: &Id, off: u64, typ: u8, body: &[u8]) -> blake3::Hash {
    frame_hasher(id, off, typ).update(body).finalize()
}
fn frame_hasher(id: &Id, off: u64, typ: u8) -> blake3::Hasher {
    let mut key = [0; 32];
    key[..16].copy_from_slice(id);
    key[16..].copy_from_slice(id);
    let mut h = blake3::Hasher::new_keyed(&key);
    h.update(&off.to_be_bytes()).update(&[typ]);
    h
}
pub(crate) fn encode(id: &Id, off: u64, typ: u8, fields: &[&[u8]]) -> Vec<u8> {
    let len = LOCATOR + wide_offset(off) + fields.iter().map(|s| s.len()).sum::<usize>();
    let mut buf = Vec::with_capacity(PREFIX + guard(len) + len + TAG);
    buf.extend(MARK);
    buf.extend((len as u32).to_be_bytes());
    buf.push(typ);
    let body_start = PREFIX + guard(len);
    buf.resize(body_start, 0);
    buf.extend(id);
    buf.extend(FRAMED);
    buf.extend(&(len as u32).to_be_bytes()[1..]);
    buf.push(u8::try_from(off).unwrap_or(u8::MAX));
    if wide_offset(off) != 0 {
        buf.extend(off.to_be_bytes());
    }
    for s in fields {
        buf.extend_from_slice(s);
    }
    // Hash the locator word as written. Old binaries see an authenticated but
    // displaced frame and refuse; they cannot silently cut a newer journal.
    let tag = digest(id, number(&buf[body_start + 16..]), typ, &buf[body_start..]);
    buf.extend(tag.as_bytes());
    buf
}

pub(crate) fn sync(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        Ok(rustix::fs::fcntl_fullfsync(file)?)
    }
    #[cfg(not(target_os = "macos"))]
    {
        file.sync_data()
    }
}
pub(crate) fn initialize(file: &File) -> io::Result<()> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(io::Error::other)?;
    file.write_all_at(&encode(&id, 0, HEADER, &[&3u32.to_be_bytes()]), 0)?;
    sync(file)
}

#[derive(Clone, Copy)]
pub(crate) struct Location {
    offset: u64,
    body_len: u32,
    pub len: u32,
}
#[derive(Clone, Copy)]
pub(crate) struct RecordLocation {
    offset: u64,
    body_len: u32,
    pub len: u32,
}

pub const PREFIX_DOMAIN: &[u8] = b"ssync/checkpoint-prefix/1";
pub fn initial_prefix() -> [u8; 32] {
    *blake3::hash(PREFIX_DOMAIN).as_bytes()
}

pub(crate) struct Index {
    pub records: Vec<RecordLocation>,
    ids: [HashMap<Id, u64>; 32],
    pub log_bytes: u64,
    pub vault: Option<(Location, [u8; 32])>,
    pub versions: u64,
    /// Canonical journal log-frame prefix digest (`ssync/checkpoint-prefix/1`).
    pub prefix: [u8; 32],
}
impl Default for Index {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            ids: Default::default(),
            log_bytes: 0,
            vault: None,
            versions: 0,
            prefix: initial_prefix(),
        }
    }
}
impl Index {
    // Grow small maps independently instead of retaining a second vault-sized
    // allocation during rehash. Random client IDs normally spread evenly;
    // skew affects allocation only, never ID equality.
    fn shard(id: &Id) -> usize {
        usize::from(id.iter().fold(0, |a, b| a ^ b) & 31)
    }
    pub fn sequence(&self, id: &Id) -> Option<u64> {
        self.ids[Self::shard(id)].get(id).copied()
    }
    pub fn head(&self) -> u64 {
        self.records.len() as u64
    }
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum End {
    Clean,
    Tail(u64),
    Refuse(&'static str),
}
pub(crate) struct Scan {
    pub index: Index,
    pub end: End,
    pub good: u64,
    pub tail_bytes: Vec<u8>,
    id: Id,
}

fn layout(prefix: &[u8]) -> Option<(u8, usize)> {
    let typ = prefix[8];
    let len = u32::from_be_bytes(prefix[4..8].try_into().unwrap()) as usize;
    // Only framing constraints here. Type-specific validity decides whether a
    // checked frame belongs in the prefix, never whether it is evidence.
    (LOCATOR..=MAX_BODY).contains(&len).then_some((typ, len))
}
struct Frame<'a> {
    id: Id,
    off: u64,
    typ: u8,
    fields: &'a [u8],
}
// Only call after layout() validated the size of body+tag.
fn checked(typ: u8, rest: &[u8]) -> Option<Frame<'_>> {
    let (body, tag) = rest.split_at(rest.len() - TAG);
    let id = body[..16].try_into().unwrap();
    let word = number(&body[16..]);
    if digest(&id, word, typ, body).as_bytes() != tag {
        return None;
    }
    // A checksum-valid but malformed locator is still evidence. Leaving its
    // impossible raw offset intact ensures it is never admitted to the index.
    let (off, fields) = match &body[16..LOCATOR] {
        packed if packed.starts_with(FRAMED) && framed_length(packed) == body.len() => {
            let compact = packed[7];
            if compact != u8::MAX {
                (u64::from(compact), &body[LOCATOR..])
            } else if body.len() >= LOCATOR + 8 && number(&body[LOCATOR..]) >= u64::from(u8::MAX) {
                (number(&body[LOCATOR..]), &body[LOCATOR + 8..])
            } else {
                (word, &body[LOCATOR..])
            }
        }
        _ => (word, &body[LOCATOR..]),
    };
    Some(Frame {
        id,
        off,
        typ,
        fields,
    })
}
fn framed_length(word: &[u8]) -> usize {
    u32::from_be_bytes([0, word[4], word[5], word[6]]) as usize
}
fn record_fields(p: &[u8]) -> Result<(u64, Id, &[u8]), &'static str> {
    let d = usize::from(*p.get(8).ok_or("invalid record length")?);
    let id_start = 9 + d;
    let payload = p
        .get(id_start + 16..)
        .filter(|s| (1..=MAX_RECORD).contains(&s.len()))
        .ok_or("invalid record length")?;
    if d > 64
        || !p[9..id_start]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(c))
    {
        return Err("invalid device");
    }
    Ok((
        number(p),
        p[id_start..id_start + 16].try_into().unwrap(),
        payload,
    ))
}

impl Index {
    fn include(&mut self, f: &Frame<'_>, body_len: usize) -> Result<(), &'static str> {
        let p = f.fields;
        match f.typ {
            LOG => {
                let (seq, id, body) = record_fields(p)?;
                if self.vault.is_none() {
                    return Err("log without a current vault header");
                }
                if seq != self.head() + 1 {
                    return Err("record sequence gap or repeat");
                }
                match self.ids[Self::shard(&id)].entry(id) {
                    std::collections::hash_map::Entry::Occupied(_) => {
                        return Err("duplicate record id");
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => entry.insert(seq),
                };
                self.log_bytes += body.len() as u64;
                let mut h = blake3::Hasher::new();
                h.update(&self.prefix);
                h.update(&seq.to_be_bytes());
                h.update(&(body.len() as u32).to_be_bytes());
                h.update(&id);
                h.update(body);
                self.prefix = *h.finalize().as_bytes();
                self.records.push(RecordLocation {
                    offset: f.off,
                    body_len: body_len as u32,
                    len: body.len() as u32,
                });
            }
            VAULT => {
                if !(41..=40 + MAX_VAULT).contains(&p.len()) {
                    return Err("invalid vault length");
                }
                let version = number(p);
                let etag: [u8; 32] = p[8..40].try_into().unwrap();
                if version != self.versions + 1 {
                    return Err("vault version gap or repeat");
                }
                if blake3::hash(&p[40..]).as_bytes() != &etag {
                    return Err("vault ETag mismatch");
                }
                self.versions = version;
                self.vault = Some((
                    Location {
                        offset: f.off,
                        body_len: body_len as u32,
                        len: (p.len() - 40) as u32,
                    },
                    etag,
                ));
            }
            HEADER => return Err("unexpected journal header"),
            _ => return Err("unknown frame type"),
        }
        Ok(())
    }
}

const UNRESOLVED: &str = "journal evidence search budget exhausted; unresolved frames";

/// Live-scrub prefix verification state: the journal identity captured from
/// the header frame, and the continuity counters. Held by the scrub session,
/// never by the journal worker; pure data with no handles.
#[derive(Debug, Default)]
pub(crate) struct PrefixState {
    pub(crate) id: Option<Id>,
    pub(crate) next_seq: u64,
    pub(crate) versions: u64,
    pub(crate) vault_seen: bool,
}

/// One verified prefix frame, reported to the scrub's bounded incremental
/// decoder.
pub(crate) struct PrefixFrame {
    /// Whole frame length in bytes (prefix + guard + body + checksum).
    pub(crate) whole: u64,
    /// Frame type byte (`HEADER`, `LOG` or `VAULT`).
    pub(crate) typ: u8,
    /// Record sequence number (LOG) or vault header version (VAULT).
    pub(crate) seq: u64,
}

/// Framing only: the whole-frame size declared by a frame prefix. Pure.
pub(crate) fn frame_whole(prefix: &[u8]) -> Option<u64> {
    let (_, len) = layout(prefix)?;
    Some((PREFIX + guard(len) + len + TAG) as u64)
}

/// Pure check of one whole journal prefix frame. `buf` begins at file offset
/// `off` and holds at least the whole frame. Validates the mark, guard, keyed
/// checksum, journal identity and frame placement and, for records and vault
/// headers, the contiguous sequence/version and header ETag continuity
/// against `state`; the journal id itself is captured from the header frame
/// at offset 0. On success `state` advances and the whole frame length is
/// returned. A malformed, foreign, displaced or discontinuous frame is an
/// error and the caller stops (the live scrub never searches a damaged
/// suffix). No I/O, no index, no mutation, no repair.
pub(crate) fn check_prefix_frame(
    buf: &[u8],
    off: u64,
    state: &mut PrefixState,
) -> Result<PrefixFrame, &'static str> {
    let pre = buf.get(..PREFIX).ok_or("short frame prefix")?;
    let (typ, len) = layout(pre).ok_or("invalid frame prefix")?;
    let pad = guard(len);
    let whole = (PREFIX + pad + len + TAG) as u64;
    if (buf.len() as u64) < whole {
        return Err("short frame body");
    }
    let rest = &buf[(PREFIX + pad)..(PREFIX + pad + len + TAG)];
    let Some(f) = checked(typ, rest) else {
        return Err("frame checksum mismatch");
    };
    if &pre[..4] != MARK {
        return Err("valid frame after damaged mark");
    }
    if buf[PREFIX..PREFIX + pad].iter().any(|&b| b != 0) {
        return Err("valid frame after damaged guard");
    }
    let mut seq = 0u64;
    if off == 0 {
        if f.typ != HEADER
            || f.off != 0
            || !(f.fields == 1u32.to_be_bytes() || f.fields == 3u32.to_be_bytes())
        {
            return Err("invalid header or unsupported journal format");
        }
        state.id = Some(f.id);
    } else {
        let Some(id) = state.id else {
            return Err("journal identity not captured");
        };
        if f.id != id || f.off != off {
            return Err("foreign or displaced frame");
        }
        match f.typ {
            LOG => {
                let (frame_seq, _, body) = record_fields(f.fields)?;
                if !state.vault_seen {
                    return Err("log without a current vault header");
                }
                if frame_seq != state.next_seq + 1 {
                    return Err("record sequence gap or repeat");
                }
                let _ = body;
                state.next_seq = frame_seq;
                seq = frame_seq;
            }
            VAULT => {
                if !(41..=40 + MAX_VAULT).contains(&f.fields.len()) {
                    return Err("invalid vault length");
                }
                let version = number(f.fields);
                let etag: [u8; 32] = f.fields[8..40].try_into().expect("fixed span");
                if version != state.versions + 1 {
                    return Err("vault version gap or repeat");
                }
                if blake3::hash(&f.fields[40..]).as_bytes() != &etag {
                    return Err("vault ETag mismatch");
                }
                state.versions = version;
                state.vault_seen = true;
                seq = version;
            }
            HEADER => return Err("unexpected journal header"),
            _ => return Err("unknown frame type"),
        }
    }
    Ok(PrefixFrame { whole, typ, seq })
}

pub(crate) fn scan(file: &File) -> io::Result<Scan> {
    use std::io::{Seek, SeekFrom};
    let size = file.metadata()?.len();
    let mut r = BufReader::with_capacity(128 * 1024, file);
    r.seek(SeekFrom::Start(0))?;
    let mut scan = Scan {
        index: Index::default(),
        end: End::Clean,
        good: 0,
        tail_bytes: Vec::new(),
        id: [0; 16],
    };
    let mut rest = Vec::new();
    while size - scan.good >= PREFIX as u64 {
        let mut pre = [0; PREFIX];
        r.read_exact(&mut pre)?;
        let Some((typ, len)) = layout(&pre) else {
            scan.tail_bytes.extend(pre);
            break;
        };
        let pad = guard(len);
        let whole = (PREFIX + pad + len + TAG) as u64;
        if size - scan.good < whole {
            scan.tail_bytes.extend(pre);
            break;
        }
        rest.resize(pad + len + TAG, 0);
        r.read_exact(&mut rest)?;
        let Some(f) = checked(typ, &rest[pad..]) else {
            scan.tail_bytes.extend(pre);
            scan.tail_bytes.extend_from_slice(&rest);
            break;
        };
        let result = if &pre[..4] != MARK {
            Err("valid frame after damaged mark")
        } else if rest[..pad].iter().any(|&b| b != 0) {
            Err("valid frame after damaged guard")
        } else if scan.good == 0 {
            if f.typ == HEADER
                && f.off == 0
                && (f.fields == 1u32.to_be_bytes() || f.fields == 3u32.to_be_bytes())
            {
                scan.id = f.id;
                Ok(())
            } else {
                Err("invalid header or unsupported journal format")
            }
        } else if f.id != scan.id || f.off != scan.good {
            Err("foreign or displaced frame")
        } else {
            scan.index.include(&f, len)
        };
        if let Err(reason) = result {
            scan.end = End::Refuse(reason);
            return Ok(scan);
        }
        scan.good += whole;
    }
    let tail = size - scan.good;
    scan.end = if scan.good == 0 {
        End::Refuse("invalid journal header")
    } else if tail == 0 {
        End::Clean
    }
    // The writer syncs one frame at a time and never writes over a failed
    // append. An honest partial append is no larger than one maximum frame.
    else if tail > MAX_FRAME as u64 {
        End::Refuse("invalid suffix larger than one frame")
    } else {
        // Finish the one sequential read. Use these same bytes for the
        // suffix search, byte comparison and any tail evidence copy.
        let consumed = scan.tail_bytes.len();
        scan.tail_bytes.resize(tail as usize, 0);
        r.read_exact(&mut scan.tail_bytes[consumed..])?;
        search::tail(&scan.tail_bytes, scan.good)?
    };
    Ok(scan)
}
impl Scan {
    pub fn following(
        &self,
        file: &File,
        mut visit: impl FnMut(u64, &str, u64) -> io::Result<()>,
    ) -> io::Result<bool> {
        let search = search::candidates(file, self.good, file.metadata()?.len(), |off, f| {
            let (kind, n) = match (f.typ, f.fields.get(..8)) {
                (LOG, Some(seq)) => ("seq", number(seq)),
                (VAULT, Some(version)) => ("vault_version", number(version)),
                (HEADER, _) => ("header", 0),
                _ => ("type", u64::from(f.typ)),
            };
            if f.id != self.id || f.off != off {
                let foreign = if f.id != self.id { "foreign " } else { "" };
                let displaced = if f.off != off { "displaced " } else { "" };
                visit(
                    off,
                    &format!("{foreign}{displaced}stored_offset={} {kind}", f.off),
                    n,
                )?;
            } else {
                visit(off, kind, n)?;
            }
            Ok(true)
        })?;
        Ok(matches!(search, search::Search::Complete))
    }
}

#[derive(Default, Clone)]
pub(crate) struct DamageFence(std::sync::Arc<std::sync::OnceLock<u64>>);
impl DamageFence {
    pub fn admit(&self) -> crate::error::Result<()> {
        match self.0.get() {
            Some(&offset) => Err(crate::error::Error::JournalFenced(offset)),
            None => Ok(()),
        }
    }
    fn read_error(&self, offset: u64, kind: io::ErrorKind) -> crate::error::Error {
        if matches!(
            kind,
            io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
        ) {
            self.0.get_or_init(|| offset);
        }
        crate::error::Error::JournalRead { offset, kind }
    }
}

/// Check the directory entry, not the target of a possible replacement symlink.
/// A missing or replaced journal is damage; other stat errors are I/O errors.
fn check_name(open: &std::fs::Metadata, path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(named) if named.is_file() && (named.dev(), named.ino()) == (open.dev(), open.ino()) => {
            Ok(())
        }
        Ok(_) => Err(io::ErrorKind::InvalidData.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(io::ErrorKind::InvalidData.into()),
        Err(e) => Err(e),
    }
}

pub(crate) fn check_named_file(file: &File, path: &Path) -> io::Result<()> {
    check_name(&file.metadata()?, path)
}

pub(crate) struct Journal {
    directory: Option<Arc<crate::directory::Directory>>, // Anonymous only in tests.
    pub fence: DamageFence,
    file: File,
    pub index: Index,
    id: Id,
    good: u64,
    dirty: bool,
    // Includes only bytes actually written by this writer, also after errors.
    expected_len: u64,
}
impl Journal {
    #[cfg(test)]
    fn open(file: File, scan: Scan) -> io::Result<Self> {
        Self::from_scan(file, scan, None)
    }
    pub fn open_named(
        file: File,
        scan: Scan,
        dir: Arc<crate::directory::Directory>,
    ) -> io::Result<Self> {
        dir.check_lock_name()?;
        check_named_file(&file, &dir.root.join("journal"))?;
        Self::from_scan(file, scan, Some(dir))
    }
    fn from_scan(
        file: File,
        scan: Scan,
        directory: Option<Arc<crate::directory::Directory>>,
    ) -> io::Result<Self> {
        if matches!(scan.end, End::Refuse(_))
            || scan.good == 0
            || file.metadata()?.len() != scan.good
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "journal at offset {}: not a complete accepted prefix",
                    scan.good
                ),
            ));
        }
        Ok(Self {
            directory,
            file,
            index: scan.index,
            id: scan.id,
            good: scan.good,
            dirty: false,
            expected_len: scan.good,
            fence: DamageFence::default(),
        })
    }
    /// Return only slices of the exact snapshot we authenticated. Read size
    /// and frame start come from the index, not the live length prefix.
    pub fn read_record<'a>(
        &self,
        seq: u64,
        buf: &'a mut Vec<u8>,
    ) -> crate::error::Result<(Id, &'a [u8])> {
        let loc = self.index.records[(seq - 1) as usize];
        let len = loc.body_len as usize;
        let start = PREFIX + guard(len);
        buf.resize(start + len + TAG, 0);
        let error = |kind| self.fence.read_error(loc.offset, kind);
        self.file
            .read_exact_at(buf, loc.offset)
            .map_err(|e| error(e.kind()))?;
        let invalid = || error(io::ErrorKind::InvalidData);
        if &buf[..4] != MARK
            || layout(buf) != Some((LOG, len))
            || buf[PREFIX..start].iter().any(|&b| b != 0)
        {
            return Err(invalid());
        }
        let f = checked(LOG, &buf[start..]).ok_or_else(invalid)?;
        let (stored_seq, id, payload) = record_fields(f.fields).map_err(|_| invalid())?;
        if f.id != self.id
            || f.off != loc.offset
            || stored_seq != seq
            || payload.len() != loc.len as usize
            || self.index.sequence(&id) != Some(seq)
        {
            return Err(invalid());
        }
        Ok((id, payload))
    }
    pub fn vault_matches(&self, expected: Option<&str>) -> crate::error::Result<bool> {
        match (expected, self.index.vault) {
            (Some(tag), Some(_)) => Ok(hex::encode(self.read_vault()?.0) == tag),
            (None, None) => Ok(true),
            _ => Ok(false),
        }
    }
    pub fn read_vault(&self) -> crate::error::Result<([u8; 32], Vec<u8>)> {
        use crate::error::Error;
        let (loc, etag) = self.index.vault.ok_or(Error::NotFound)?;
        let len = loc.body_len as usize;
        let start = PREFIX + guard(len);
        let mut frame = vec![0; start + len + TAG];
        self.file
            .read_exact_at(&mut frame, loc.offset)
            .map_err(|e| self.fence.read_error(loc.offset, e.kind()))?;
        let p = &frame[start + len - 40 - loc.len as usize..start + len];
        if p[8..40] != etag || blake3::hash(&p[40..]).as_bytes() != &etag {
            self.fence.0.get_or_init(|| loc.offset);
            return Err(Error::DamagedHeader(loc.offset));
        }
        if &frame[..4] != MARK
            || layout(&frame) != Some((VAULT, len))
            || frame[PREFIX..start].iter().any(|&b| b != 0)
            || !checked(VAULT, &frame[start..]).is_some_and(|f| {
                f.id == self.id
                    && f.off == loc.offset
                    && f.fields.len() == 40 + loc.len as usize
                    && number(f.fields) == self.index.versions
            })
        {
            return Err(self
                .fence
                .read_error(loc.offset, io::ErrorKind::InvalidData));
        }
        Ok((etag, p[40..].to_vec()))
    }
    /// Length of the committed prefix.
    pub fn committed(&self) -> u64 {
        self.good
    }
    pub fn read_committed(&self, offset: u64, max: u64) -> crate::error::Result<Vec<u8>> {
        self.check_file()?;
        let left = self
            .good
            .checked_sub(offset)
            .ok_or(crate::error::Error::Range(self.good))?;
        let mut out = vec![0; left.min(max) as usize];
        self.file
            .read_exact_at(&mut out, offset)
            .map_err(|e| self.fence.read_error(offset, e.kind()))?;
        Ok(out)
    }
    /// Append the whole frames at the start of `bytes`, copied from another
    /// journal with this prefix. Every frame passes the checks of `scan` in
    /// memory before the first byte is written. Returns the length consumed.
    pub fn extend_verified(&mut self, bytes: &[u8]) -> crate::error::Result<usize> {
        self.barrier()?;
        self.check_file()?;
        let mut state = PrefixState {
            id: Some(self.id),
            next_seq: self.index.head(),
            versions: self.index.versions,
            vault_seen: self.index.vault.is_some(),
        };
        let mut used = 0;
        let mut frames = Vec::new();
        let mut ids = std::collections::HashSet::new();
        while let Some(pre) = bytes.get(used..used + PREFIX) {
            let whole = frame_whole(pre).ok_or(crate::error::Error::Conflict)? as usize;
            let Some(frame) = bytes.get(used..used + whole) else {
                break;
            };
            check_prefix_frame(frame, self.good + used as u64, &mut state)
                .map_err(|_| crate::error::Error::Conflict)?;
            let len = layout(pre).ok_or(crate::error::Error::Internal)?.1;
            let checked = checked(pre[8], &frame[PREFIX + guard(len)..])
                .ok_or(crate::error::Error::Internal)?;
            if checked.typ == LOG {
                let (_, id, _) =
                    record_fields(checked.fields).map_err(|_| crate::error::Error::Conflict)?;
                if self.index.sequence(&id).is_some() || !ids.insert(id) {
                    return Err(crate::error::Error::Conflict);
                }
            }
            frames.push((checked, len));
            used += whole;
        }
        if used == 0 {
            return Ok(0);
        }
        self.dirty = true;
        self.expected_len += used as u64;
        if let Err(e) = self.file.write_all_at(&bytes[..used], self.good) {
            // Resync the length a partial write left, so barrier() can cut it.
            self.expected_len = self.file.metadata()?.len();
            return Err(e.into());
        }
        sync(&self.file)?;
        if !crate::readback::matches_bytes_at(&self.file, self.good, &bytes[..used])
            .map_err(|e| self.fence.read_error(self.good, e.kind()))?
        {
            return Err(self.fence.read_error(self.good, io::ErrorKind::InvalidData));
        }
        for (frame, len) in &frames {
            self.index.include(frame, *len).map_err(io::Error::other)?;
        }
        self.good += used as u64;
        self.dirty = false;
        Ok(used)
    }
    pub fn check_lock(&self) -> crate::error::Result<()> {
        if let Some(dir) = &self.directory {
            dir.check_lock_name()
                .map_err(|e| self.fence.read_error(self.good, e.kind()))?;
        }
        Ok(())
    }
    pub fn check_file(&self) -> crate::error::Result<()> {
        self.fence.admit()?;
        self.check_lock()?;
        let open = self.file.metadata()?;
        if let Some(dir) = &self.directory {
            check_name(&open, &dir.root.join("journal"))
                .map_err(|e| self.fence.read_error(self.good, e.kind()))?;
        }
        let size = open.len();
        if size != self.expected_len {
            return Err(self
                .fence
                .read_error(size.min(self.good), io::ErrorKind::InvalidData));
        }
        Ok(())
    }
    pub fn barrier(&mut self) -> crate::error::Result<()> {
        if self.dirty {
            // Even a blob publication may enter this rollback path. Once a
            // checked prefix has failed, leave all journal bytes for restart.
            self.check_file()?;
            self.file.set_len(self.good)?;
            self.expected_len = self.good;
            sync(&self.file)?;
            self.dirty = false;
        }
        Ok(())
    }
    fn append(
        &mut self,
        typ: u8,
        fields: &[&[u8]],
        sync_frame: impl FnOnce(&File) -> io::Result<()>,
    ) -> crate::error::Result<()> {
        self.barrier()?;
        self.check_file()?;
        let frame = encode(&self.id, self.good, typ, fields);
        let len = layout(&frame).ok_or(crate::error::Error::Internal)?.1;
        self.dirty = true;
        let mut remaining = frame.as_slice();
        while !remaining.is_empty() {
            match self.file.write_at(remaining, self.expected_len) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
                Ok(n) => {
                    self.expected_len += n as u64;
                    remaining = &remaining[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        sync_frame(&self.file)?;
        // A successful sync can still have stored different bytes. Diagnose
        // that before publishing anything; the fence also prevents rollback
        // from destroying the suspect range before restart inspects it.
        if !crate::readback::matches_bytes_at(&self.file, self.good, &frame)
            .map_err(|e| self.fence.read_error(self.good, e.kind()))?
        {
            return Err(self.fence.read_error(self.good, io::ErrorKind::InvalidData));
        }
        self.index
            .include(
                &Frame {
                    id: self.id,
                    off: self.good,
                    typ,
                    fields: &frame
                        [PREFIX + guard(len) + LOCATOR + wide_offset(self.good)..frame.len() - TAG],
                },
                len,
            )
            .map_err(io::Error::other)?;
        self.good += frame.len() as u64;
        self.dirty = false;
        Ok(())
    }
    pub fn record(&mut self, id: Id, device: &str, body: &[u8]) -> crate::error::Result<()> {
        self.append(
            LOG,
            &[
                &(self.index.head() + 1).to_be_bytes(),
                &[device.len() as u8],
                device.as_bytes(),
                &id,
                body,
            ],
            sync,
        )
    }
    pub fn vault(&mut self, etag: &[u8; 32], body: &[u8]) -> crate::error::Result<()> {
        self.append(
            VAULT,
            &[&(self.index.versions + 1).to_be_bytes(), etag, body],
            sync,
        )
    }
}
