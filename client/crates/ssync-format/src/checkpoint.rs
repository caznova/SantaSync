//! The encrypted checkpoint cache: prefix chain, AEAD envelope and the versioned
//! logical state encoding (`docs/FORMAT.md` §7).
//!
//! A checkpoint is a hint, never authority: only the AEAD bindings and the
//! supported encoding version are enforced here. Everything else a reader does
//! with a checkpoint (install, tail replay, `after=0` fallback) lives in the core.
//!
//! Pure library: no I/O, network or database.

use crate::keys::CheckpointKey;
use crate::{Error, Hash, Id, Result};
use zeroize::Zeroizing;

/// Domain of the checkpoint prefix chain: `D0 = BLAKE3(ASCII domain)`,
/// `Di = BLAKE3(Di-1 || exact protocol section 7 frame at i)`.
pub const PREFIX_DOMAIN: &[u8] = b"ssync/checkpoint-prefix/1";
/// Fixed ASCII prefix of the envelope AAD, binding the sealed state to the
/// vault, the checkpoint sequence, the prefix digest and the publication header.
pub const AAD_DOMAIN: &[u8] = b"ssync/checkpoint/1";
/// Wire format version of the state encoding. A reader accepts exactly this.
pub const STATE_VERSION: u8 = 1;
pub const ENVELOPE_OVERHEAD: u64 = crate::crypto::OVERHEAD as u64;

/// Reducer identity the state was produced with (FORMAT.md §5.2). A bootstrap
/// refuses a state written by a reducer it does not implement exactly.
pub const REDUCER_VERSION: u32 = 1;

/// `D0`: the first prefix digest, over the domain alone.
pub fn prefix_initial() -> Hash {
    *blake3::hash(PREFIX_DOMAIN).as_bytes()
}

/// `Di` from `Di-1` and the exact log frame the server stores at position `i`:
/// `seq` (8 bytes, big-endian) || `len` (4 bytes, big-endian) || record id || payload.
pub fn prefix_next(previous: &Hash, frame: &[u8]) -> Hash {
    let mut h = blake3::Hasher::new();
    h.update(previous);
    h.update(frame);
    *h.finalize().as_bytes()
}

/// The exact frame bytes of one log entry, as the prefix chain consumes them.
pub fn frame_bytes(seq: u64, record_id: &Id, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(28 + payload.len());
    frame.extend_from_slice(&seq.to_be_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(record_id);
    frame.extend_from_slice(payload);
    frame
}

/// AAD = fixed ASCII domain || vault id || u64be(seq) || raw prefix || raw publication
/// header digest. Every binding is authenticated; none is trusted from the wire alone.
pub fn envelope_aad(vault_id: &Id, seq: u64, prefix: &Hash, header_digest: &Hash) -> Vec<u8> {
    let mut aad = Vec::with_capacity(AAD_DOMAIN.len() + 16 + 8 + 32 + 32);
    aad.extend_from_slice(AAD_DOMAIN);
    aad.extend_from_slice(vault_id);
    aad.extend_from_slice(&seq.to_be_bytes());
    aad.extend_from_slice(prefix);
    aad.extend_from_slice(header_digest);
    aad
}

/// Seal the encoded state: versioned authenticated envelope, fresh random nonce
/// (`crypto::seal_frame` layout: version byte 1 || nonce || ciphertext || tag).
pub fn seal(key: &CheckpointKey, aad: &[u8], state: &[u8]) -> Result<Vec<u8>> {
    let nonce = crate::crypto::FreshNonce::new()?;
    crate::crypto::seal_frame(key.as_bytes(), nonce, aad, state)
}

/// Open a sealed checkpoint. Authentication failure covers tampered bytes, a
/// wrong key, and every binding mismatch (vault, sequence, prefix, header).
pub fn open(key: &CheckpointKey, aad: &[u8], sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let plain = crate::crypto::open_frame(key.as_bytes(), aad, sealed)?;
    Ok(Zeroizing::new(plain))
}

/// One node row of the replayed state, exactly as the reducer keeps it.
/// Device-local columns (`covered`, `local_bytes`) are not part of the state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointNode {
    pub id: Id,
    pub parent: Id,
    pub name: String,
    pub display: String,
    pub kind: crate::NodeKind,
    pub mtime_ms: i64,
    pub seq: u64,
    pub created_seq: u64,
    pub removed: bool,
    pub visible: bool,
    /// `(source record seq, op index)` of the file version this row shows.
    pub src: Option<(u64, u32)>,
    pub size: u64,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    pub taken_at_ms: i64,
    pub thumb: Option<Hash>,
}

/// One chunk locator of a file version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointChunk {
    pub node: Id,
    pub idx: u32,
    pub blob: Hash,
    pub plain_len: u64,
}

/// One replayed record: id, sequence and, when a node still needs a FileInfo
/// from it, the exact encrypted payload bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointSeen {
    pub seq: u64,
    pub rid: Id,
    pub payload: Option<Vec<u8>>,
}

/// One writer's replayed counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointCounter {
    pub device: Id,
    pub highest: u64,
}

/// The complete server-derived state at one sequence number. Pins, settings,
/// local availability and the cursor are device state and never enter here.
/// The publication bindings are repeated inside the sealed state: the AAD
/// authenticates them, and the reader additionally requires the plaintext to
/// carry the very same values, so no wire metadata alone selects identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointState {
    pub seq: u64,
    pub vault: Id,
    pub prefix: Hash,
    pub header_digest: Hash,
    pub nodes: Vec<CheckpointNode>,
    pub chunks: Vec<CheckpointChunk>,
    pub seen: Vec<CheckpointSeen>,
    pub counters: Vec<CheckpointCounter>,
}

// Section identifiers, one byte each, so a damaged or truncated stream fails at
// the section header instead of misreading rows.
const SECTION_NODES: u8 = 1;
const SECTION_CHUNKS: u8 = 2;
const SECTION_SEEN: u8 = 3;
const SECTION_COUNTERS: u8 = 4;

// Exact per-row wire minima (empty strings, no optional fields present), so
// the section-count guard can never reject a valid state: an over-estimate
// here made `decode_state` refuse legitimate histories of a few hundred
// records (most `seen` rows carry no payload — a row is 25 bytes, not 29 —
// and a minimal node row is 105 bytes, not 114). The guard still bounds the
// count by the remaining input, because every real row consumes at least
// these bytes.
const MIN_NODE_BYTES: usize =
    16 + 16 + 4 + 4 + 1 + 8 + 8 + 8 + 1 + 1 + 1 + 8 + 4 + 4 + 4 + 8 + 8 + 1;
const MIN_CHUNK_BYTES: usize = 16 + 4 + 32 + 8;
const MIN_SEEN_BYTES: usize = 8 + 16 + 1;
const MIN_COUNTER_BYTES: usize = 16 + 8;

/// Exact lower bound of any row encoding (v1 or compact) for these section
/// counts; `None` on overflow. Lets a caller refuse a state that can never
/// fit before materializing it.
pub fn min_rows_bytes(nodes: u64, chunks: u64, seen: u64, counters: u64) -> Option<u64> {
    let header = 1 + 4 + 8 + 16 + 32 + 32 + 4 * (1 + 8);
    [
        (nodes, MIN_NODE_BYTES),
        (chunks, MIN_CHUNK_BYTES),
        (seen, MIN_SEEN_BYTES),
        (counters, MIN_COUNTER_BYTES),
    ]
    .into_iter()
    .try_fold(header, |sum: u64, (n, min)| {
        sum.checked_add(n.checked_mul(min as u64)?)
    })
}

/// Exact `(compact rows, v1)` encoded lengths from the row minima plus every
/// variable column and presence flag; `None` on overflow.
pub fn exact_rows_bytes(
    min: u64,
    strings: u64,
    srcs: u64,
    thumbs: u64,
    payloads: u64,
    payload_bytes: u64,
) -> Option<(u64, u64)> {
    let rows = min
        .checked_add(strings)?
        .checked_add(srcs.checked_mul(8 + 4)?)?
        .checked_add(thumbs.checked_mul(32)?)?;
    let full = rows
        .checked_add(payloads.checked_mul(4)?)?
        .checked_add(payload_bytes)?;
    Some((rows, full))
}

struct Writer<'a> {
    out: &'a mut Vec<u8>,
}

impl Writer<'_> {
    fn blob(&mut self, b: &[u8]) {
        self.out.extend_from_slice(&(b.len() as u32).to_be_bytes());
        self.out.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.out.extend_from_slice(&(s.len() as u32).to_be_bytes());
        self.out.extend_from_slice(s.as_bytes());
    }
    fn u8(&mut self, v: u8) {
        self.out.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.out.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.out.extend_from_slice(&v.to_be_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.out.extend_from_slice(&v.to_be_bytes());
    }
    fn count(&mut self, n: usize) {
        self.u64(n as u64);
    }
}

struct Reader<'a> {
    input: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(n).ok_or(Error::Decode)?;
        if end > self.input.len() {
            return Err(Error::Decode);
        }
        let out = &self.input[self.at..end];
        self.at = end;
        Ok(out)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn id(&mut self) -> Result<Id> {
        Ok(self.take(16)?.try_into().unwrap())
    }
    fn hash(&mut self) -> Result<Hash> {
        Ok(self.take(32)?.try_into().unwrap())
    }
    /// A length-prefixed byte string, bounded by what is left.
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }
    fn str(&mut self) -> Result<String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| Error::Decode)
    }
    /// A section count, bounded so a corrupt count cannot drive an allocation
    /// larger than the remaining input could possibly justify.
    fn count(&mut self, min_row: usize) -> Result<usize> {
        let n = self.u64()? as usize;
        let left = self.input.len() - self.at;
        if min_row.checked_mul(n).is_none_or(|need| need > left) {
            return Err(Error::Decode);
        }
        Ok(n)
    }
    fn done(&self) -> Result<()> {
        if self.at != self.input.len() {
            return Err(Error::Decode);
        }
        Ok(())
    }
}

fn bool_at_least(v: u8) -> Result<bool> {
    match v {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error::Decode),
    }
}

/// Fixed header bindings of a `CheckpointState` stream (`STATE_VERSION = 1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointHeader {
    pub seq: u64,
    pub vault: Id,
    pub prefix: Hash,
    pub header_digest: Hash,
}

/// Streaming `STATE_VERSION = 1` encoder that writes rows directly into a single pre-sized
/// zeroizing buffer without materializing intermediate `Vec<CheckpointNode>` or
/// `Vec<CheckpointChunk>` collections. Wire output is byte-for-byte identical to [`encode_state`].
pub struct CheckpointStreamEncoder {
    out: Zeroizing<Vec<u8>>,
    include_payloads: bool,
}

impl CheckpointStreamEncoder {
    pub fn with_capacity(
        header: CheckpointHeader,
        capacity: usize,
        include_payloads: bool,
    ) -> Self {
        let mut out = Zeroizing::new(Vec::with_capacity(capacity.max(129)));
        {
            let mut w = Writer { out: &mut out };
            w.u8(STATE_VERSION);
            w.u32(REDUCER_VERSION);
            w.u64(header.seq);
            w.out.extend_from_slice(&header.vault);
            w.out.extend_from_slice(&header.prefix);
            w.out.extend_from_slice(&header.header_digest);
        }
        Self {
            out,
            include_payloads,
        }
    }

    pub fn begin_nodes(&mut self, count: u64) {
        let mut w = Writer { out: &mut self.out };
        w.u8(SECTION_NODES);
        w.u64(count);
    }

    pub fn write_node(&mut self, n: &CheckpointNode) {
        let mut w = Writer { out: &mut self.out };
        write_node_row(&mut w, n);
    }

    pub fn begin_chunks(&mut self, count: u64) {
        let mut w = Writer { out: &mut self.out };
        w.u8(SECTION_CHUNKS);
        w.u64(count);
    }

    pub fn write_chunk(&mut self, c: &CheckpointChunk) {
        let mut w = Writer { out: &mut self.out };
        write_chunk_row(&mut w, c);
    }

    pub fn begin_seen(&mut self, count: u64) {
        let mut w = Writer { out: &mut self.out };
        w.u8(SECTION_SEEN);
        w.u64(count);
    }

    pub fn write_seen(&mut self, seq: u64, rid: &Id, payload: Option<&[u8]>) {
        let include = self.include_payloads;
        let mut w = Writer { out: &mut self.out };
        w.u64(seq);
        w.out.extend_from_slice(rid);
        match payload {
            Some(p) if include => {
                w.u8(1);
                w.blob(p);
            }
            _ => w.u8(0),
        }
    }

    pub fn begin_counters(&mut self, count: u64) {
        let mut w = Writer { out: &mut self.out };
        w.u8(SECTION_COUNTERS);
        w.u64(count);
    }

    pub fn write_counter(&mut self, c: &CheckpointCounter) {
        let mut w = Writer { out: &mut self.out };
        w.out.extend_from_slice(&c.device);
        w.u64(c.highest);
    }

    pub fn finish(self) -> Zeroizing<Vec<u8>> {
        self.out
    }

    pub fn finish_compact(self) -> Result<Option<Zeroizing<Vec<u8>>>> {
        compress_compact_rows(&self.out)
    }
}

fn write_node_row(w: &mut Writer<'_>, n: &CheckpointNode) {
    w.out.extend_from_slice(&n.id);
    w.out.extend_from_slice(&n.parent);
    w.str(&n.name);
    w.str(&n.display);
    w.u8(match n.kind {
        crate::NodeKind::Dir => 1,
        crate::NodeKind::File => 2,
        crate::NodeKind::Unspecified => unreachable!(),
    });
    w.i64(n.mtime_ms);
    w.u64(n.seq);
    w.u64(n.created_seq);
    w.u8(n.removed as u8);
    w.u8(n.visible as u8);
    match n.src {
        Some((seq, op)) => {
            w.u8(1);
            w.u64(seq);
            w.u32(op);
        }
        None => w.u8(0),
    }
    w.u64(n.size);
    w.str(&n.mime);
    w.u32(n.width);
    w.u32(n.height);
    w.u64(n.duration_ms);
    w.i64(n.taken_at_ms);
    match n.thumb {
        Some(t) => {
            w.u8(1);
            w.out.extend_from_slice(&t);
        }
        None => w.u8(0),
    }
}

fn write_chunk_row(w: &mut Writer<'_>, c: &CheckpointChunk) {
    w.out.extend_from_slice(&c.node);
    w.u32(c.idx);
    w.out.extend_from_slice(&c.blob);
    w.u64(c.plain_len);
}

fn compress_compact_rows(rows: &[u8]) -> Result<Option<Zeroizing<Vec<u8>>>> {
    if rows.len() > MAX_COMPACT_PLAINTEXT {
        return Ok(None);
    }
    let compressed = Zeroizing::new(
        zstd::bulk::compress(rows, 3).map_err(|_| Error::Invalid("checkpoint compression"))?,
    );
    let mut output = Zeroizing::new(Vec::with_capacity(5 + compressed.len()));
    output.push(COMPACT_STATE_VERSION);
    output.extend_from_slice(&(rows.len() as u32).to_be_bytes());
    output.extend_from_slice(&compressed);
    Ok(Some(output))
}

/// Unwraps an authenticated checkpoint plaintext envelope into raw `STATE_VERSION = 1` bytes.
/// For `STATE_VERSION = 1`, passes `opened` straight through with zero copies; for
/// `COMPACT_STATE_VERSION = 2`, decompresses the bounded Zstd frame and immediately zeroizes `opened`.
pub fn unwrap_bootstrap_plaintext(
    opened: Zeroizing<Vec<u8>>,
) -> Result<(Zeroizing<Vec<u8>>, bool)> {
    if opened.first() != Some(&COMPACT_STATE_VERSION) {
        return Ok((opened, false));
    }
    let error = |_| Error::Invalid("compact checkpoint frame");
    let len = u32::from_be_bytes(
        opened
            .get(1..5)
            .ok_or(Error::Decode)?
            .try_into()
            .map_err(|_| Error::Decode)?,
    ) as usize;
    let body = &opened[5..];
    if len > MAX_COMPACT_PLAINTEXT
        || len == 0
        || zstd::zstd_safe::get_frame_content_size(body).map_err(|_| Error::Decode)?
            != Some(len as u64)
        || zstd::zstd_safe::find_frame_compressed_size(body).map_err(|_| Error::Decode)?
            != body.len()
    {
        return Err(Error::Decode);
    }
    let mut decoder = zstd::bulk::Decompressor::new().map_err(error)?;
    decoder
        .set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(27))
        .map_err(error)?;
    let decoded = Zeroizing::new(decoder.decompress(body, len).map_err(error)?);
    drop(opened);
    if decoded.len() != len {
        return Err(Error::Decode);
    }
    Ok((decoded, true))
}

/// Zero-materialization preflight validator over a `STATE_VERSION = 1` stream.
/// Verifies every section tag, row count, UTF-8 string, flag, and `seen` bound without allocating
/// node/chunk vectors. When `compact == true`, also verifies `seen` carries no embedded payloads,
/// is strictly increasing by `seq`, and returns the sparse `BTreeMap<u64, Id>` of `(src_seq -> rid)`
/// referenced by `nodes.src` so callers can rehydrate only needed source frames from the log.
pub fn inspect_checkpoint_stream(
    plain: &[u8],
    compact: bool,
) -> Result<(CheckpointHeader, std::collections::BTreeMap<u64, Id>)> {
    let mut r = Reader {
        input: plain,
        at: 0,
    };
    if r.u8()? != STATE_VERSION {
        return Err(Error::Invalid("checkpoint state version"));
    }
    if r.u32()? != REDUCER_VERSION {
        return Err(Error::Invalid("checkpoint reducer version"));
    }
    let header = CheckpointHeader {
        seq: r.u64()?,
        vault: r.id()?,
        prefix: r.hash()?,
        header_digest: r.hash()?,
    };
    if r.u8()? != SECTION_NODES {
        return Err(Error::Decode);
    }
    let n_nodes = r.count(MIN_NODE_BYTES)?;
    let mut needed_seqs = std::collections::BTreeSet::new();
    for _ in 0..n_nodes {
        let _id = r.take(16)?;
        let _parent = r.take(16)?;
        std::str::from_utf8(r.bytes()?).map_err(|_| Error::Decode)?;
        std::str::from_utf8(r.bytes()?).map_err(|_| Error::Decode)?;
        if !matches!(r.u8()?, 1 | 2) {
            return Err(Error::Decode);
        }
        let _mtime = r.i64()?;
        let _row_seq = r.u64()?;
        let _created = r.u64()?;
        bool_at_least(r.u8()?)?;
        bool_at_least(r.u8()?)?;
        match r.u8()? {
            0 => {}
            1 => {
                let src_seq = r.u64()?;
                let _src_op = r.u32()?;
                if compact {
                    needed_seqs.insert(src_seq);
                }
            }
            _ => return Err(Error::Decode),
        }
        let _size = r.u64()?;
        std::str::from_utf8(r.bytes()?).map_err(|_| Error::Decode)?;
        let _w = r.u32()?;
        let _h = r.u32()?;
        let _dur = r.u64()?;
        let _taken = r.i64()?;
        match r.u8()? {
            0 => {}
            1 => {
                let _thumb = r.take(32)?;
            }
            _ => return Err(Error::Decode),
        }
    }
    if r.u8()? != SECTION_CHUNKS {
        return Err(Error::Decode);
    }
    let n_chunks = r.count(MIN_CHUNK_BYTES)?;
    r.take(n_chunks * MIN_CHUNK_BYTES)?;

    if r.u8()? != SECTION_SEEN {
        return Err(Error::Decode);
    }
    let n_seen = r.count(MIN_SEEN_BYTES)?;
    let mut prev_seq: Option<u64> = None;
    let mut last_seq: Option<u64> = None;
    let mut needed_rids = std::collections::BTreeMap::new();
    for _ in 0..n_seen {
        let seen_seq = r.u64()?;
        let rid = r.id()?;
        if compact && prev_seq.is_some_and(|p| p >= seen_seq) {
            return Err(Error::Decode);
        }
        prev_seq = Some(seen_seq);
        last_seq = Some(seen_seq);
        match r.u8()? {
            0 => {}
            1 => {
                if compact {
                    return Err(Error::Decode);
                }
                let _payload = r.bytes()?;
            }
            _ => return Err(Error::Decode),
        }
        if compact && needed_seqs.remove(&seen_seq) {
            needed_rids.insert(seen_seq, rid);
        }
    }
    if compact && !needed_seqs.is_empty() {
        // Every referenced node `src` must exist in `seen`.
        return Err(Error::Decode);
    }
    if last_seq.is_some_and(|s| s > header.seq) {
        return Err(Error::Decode);
    }
    if r.u8()? != SECTION_COUNTERS {
        return Err(Error::Decode);
    }
    let n_counters = r.count(MIN_COUNTER_BYTES)?;
    r.take(n_counters * MIN_COUNTER_BYTES)?;
    r.done()?;
    Ok((header, needed_rids))
}

/// Streaming section-by-section decoder for `STATE_VERSION = 1` checkpoint bytes.
pub struct CheckpointStreamDecoder<'a> {
    r: Reader<'a>,
    header: CheckpointHeader,
}

impl<'a> CheckpointStreamDecoder<'a> {
    pub fn new(plain: &'a [u8]) -> Result<Self> {
        let mut r = Reader {
            input: plain,
            at: 0,
        };
        if r.u8()? != STATE_VERSION {
            return Err(Error::Invalid("checkpoint state version"));
        }
        if r.u32()? != REDUCER_VERSION {
            return Err(Error::Invalid("checkpoint reducer version"));
        }
        let header = CheckpointHeader {
            seq: r.u64()?,
            vault: r.id()?,
            prefix: r.hash()?,
            header_digest: r.hash()?,
        };
        Ok(Self { r, header })
    }

    pub fn header(&self) -> &CheckpointHeader {
        &self.header
    }

    pub fn read_nodes<E: From<Error>>(
        &mut self,
        mut on_node: impl FnMut(CheckpointNode) -> std::result::Result<(), E>,
    ) -> std::result::Result<usize, E> {
        if self.r.u8()? != SECTION_NODES {
            return Err(Error::Decode.into());
        }
        let n = self.r.count(MIN_NODE_BYTES)?;
        for _ in 0..n {
            let id = self.r.id()?;
            let parent = self.r.id()?;
            let name = self.r.str()?;
            let display = self.r.str()?;
            let kind = match self.r.u8()? {
                1 => crate::NodeKind::Dir,
                2 => crate::NodeKind::File,
                _ => return Err(Error::Decode.into()),
            };
            let mtime_ms = self.r.i64()?;
            let row_seq = self.r.u64()?;
            let created_seq = self.r.u64()?;
            let removed = bool_at_least(self.r.u8()?)?;
            let visible = bool_at_least(self.r.u8()?)?;
            let src = match self.r.u8()? {
                0 => None,
                1 => Some((self.r.u64()?, self.r.u32()?)),
                _ => return Err(Error::Decode.into()),
            };
            let size = self.r.u64()?;
            let mime = self.r.str()?;
            let width = self.r.u32()?;
            let height = self.r.u32()?;
            let duration_ms = self.r.u64()?;
            let taken_at_ms = self.r.i64()?;
            let thumb = match self.r.u8()? {
                0 => None,
                1 => Some(self.r.hash()?),
                _ => return Err(Error::Decode.into()),
            };
            on_node(CheckpointNode {
                id,
                parent,
                name,
                display,
                kind,
                mtime_ms,
                seq: row_seq,
                created_seq,
                removed,
                visible,
                src,
                size,
                mime,
                width,
                height,
                duration_ms,
                taken_at_ms,
                thumb,
            })?;
        }
        Ok(n)
    }

    pub fn read_chunks<E: From<Error>>(
        &mut self,
        mut on_chunk: impl FnMut(CheckpointChunk) -> std::result::Result<(), E>,
    ) -> std::result::Result<usize, E> {
        if self.r.u8()? != SECTION_CHUNKS {
            return Err(Error::Decode.into());
        }
        let n = self.r.count(MIN_CHUNK_BYTES)?;
        for _ in 0..n {
            let node = self.r.id()?;
            let idx = self.r.u32()?;
            let blob = self.r.hash()?;
            let plain_len = self.r.u64()?;
            on_chunk(CheckpointChunk {
                node,
                idx,
                blob,
                plain_len,
            })?;
        }
        Ok(n)
    }

    pub fn read_seen<E: From<Error>>(
        &mut self,
        mut on_seen: impl FnMut(u64, Id, Option<&'a [u8]>) -> std::result::Result<(), E>,
    ) -> std::result::Result<usize, E> {
        if self.r.u8()? != SECTION_SEEN {
            return Err(Error::Decode.into());
        }
        let n = self.r.count(MIN_SEEN_BYTES)?;
        for _ in 0..n {
            let seen_seq = self.r.u64()?;
            let rid = self.r.id()?;
            let payload = match self.r.u8()? {
                0 => None,
                1 => Some(self.r.bytes()?),
                _ => return Err(Error::Decode.into()),
            };
            on_seen(seen_seq, rid, payload)?;
        }
        Ok(n)
    }

    pub fn read_counters<E: From<Error>>(
        &mut self,
        mut on_counter: impl FnMut(CheckpointCounter) -> std::result::Result<(), E>,
    ) -> std::result::Result<usize, E> {
        if self.r.u8()? != SECTION_COUNTERS {
            return Err(Error::Decode.into());
        }
        let n = self.r.count(MIN_COUNTER_BYTES)?;
        for _ in 0..n {
            let device = self.r.id()?;
            let highest = self.r.u64()?;
            on_counter(CheckpointCounter { device, highest })?;
        }
        Ok(n)
    }

    pub fn finish(self) -> Result<()> {
        self.r.done()
    }
}

/// Encode the state for sealing. The encoding is deterministic for equal states.
pub fn encode_state(state: &CheckpointState) -> Vec<u8> {
    encode_rows(state, true)
}

pub const MAX_COMPACT_PLAINTEXT: usize = 128 * 1024 * 1024;
const COMPACT_STATE_VERSION: u8 = 2;

/// Optional inner encoding when v1 cannot fit the server's ciphertext slot.
/// The core must recover referenced source frames from the verified prefix.
pub fn encode_compact_state(state: &CheckpointState) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let rows = Zeroizing::new(encode_rows(state, false));
    if rows.len() > MAX_COMPACT_PLAINTEXT {
        return Ok(None);
    }
    let compressed = Zeroizing::new(
        zstd::bulk::compress(&rows, 3).map_err(|_| Error::Invalid("checkpoint compression"))?,
    );
    let mut output = Zeroizing::new(Vec::with_capacity(5 + compressed.len()));
    output.push(COMPACT_STATE_VERSION);
    output.extend_from_slice(&(rows.len() as u32).to_be_bytes());
    output.extend_from_slice(&compressed);
    Ok(Some(output))
}

/// Decode either inner encoding. `true` signals that source bytes must be
/// rehydrated before install. No decompressor runs before envelope AEAD.
pub fn decode_bootstrap_state(plain: &[u8]) -> Result<(CheckpointState, bool)> {
    if plain.first() != Some(&COMPACT_STATE_VERSION) {
        return decode_state(plain).map(|state| (state, false));
    }
    let error = |_| Error::Invalid("compact checkpoint frame");
    let len = u32::from_be_bytes(
        plain
            .get(1..5)
            .ok_or(Error::Decode)?
            .try_into()
            .map_err(|_| Error::Decode)?,
    ) as usize;
    let body = &plain[5..];
    if len > MAX_COMPACT_PLAINTEXT
        || len == 0
        || zstd::zstd_safe::get_frame_content_size(body).map_err(|_| Error::Decode)?
            != Some(len as u64)
        || zstd::zstd_safe::find_frame_compressed_size(body).map_err(|_| Error::Decode)?
            != body.len()
    {
        return Err(Error::Decode);
    }
    let mut decoder = zstd::bulk::Decompressor::new().map_err(error)?;
    decoder
        .set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(27))
        .map_err(error)?;
    let decoded = Zeroizing::new(decoder.decompress(body, len).map_err(error)?);
    if decoded.len() != len {
        return Err(Error::Decode);
    }
    let state = decode_state(&decoded)?;
    if state.seen.iter().any(|s| s.payload.is_some()) {
        return Err(Error::Decode);
    }
    Ok((state, true))
}

fn encode_rows(state: &CheckpointState, include_payloads: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut w = Writer { out: &mut out };
    w.u8(STATE_VERSION);
    w.u32(REDUCER_VERSION);
    w.u64(state.seq);
    w.out.extend_from_slice(&state.vault);
    w.out.extend_from_slice(&state.prefix);
    w.out.extend_from_slice(&state.header_digest);
    w.u8(SECTION_NODES);
    w.count(state.nodes.len());
    for n in &state.nodes {
        w.out.extend_from_slice(&n.id);
        w.out.extend_from_slice(&n.parent);
        w.str(&n.name);
        w.str(&n.display);
        w.u8(match n.kind {
            crate::NodeKind::Dir => 1,
            crate::NodeKind::File => 2,
            // The store only ever holds Dir or File; the wire's Unspecified
            // never reaches a replayed state.
            crate::NodeKind::Unspecified => unreachable!(),
        });
        w.i64(n.mtime_ms);
        w.u64(n.seq);
        w.u64(n.created_seq);
        w.u8(n.removed as u8);
        w.u8(n.visible as u8);
        match n.src {
            Some((seq, op)) => {
                w.u8(1);
                w.u64(seq);
                w.u32(op);
            }
            None => w.u8(0),
        }
        w.u64(n.size);
        w.str(&n.mime);
        w.u32(n.width);
        w.u32(n.height);
        w.u64(n.duration_ms);
        w.i64(n.taken_at_ms);
        match n.thumb {
            Some(t) => {
                w.u8(1);
                w.out.extend_from_slice(&t);
            }
            None => w.u8(0),
        }
    }
    w.u8(SECTION_CHUNKS);
    w.count(state.chunks.len());
    for c in &state.chunks {
        w.out.extend_from_slice(&c.node);
        w.u32(c.idx);
        w.out.extend_from_slice(&c.blob);
        w.u64(c.plain_len);
    }
    w.u8(SECTION_SEEN);
    w.count(state.seen.len());
    for s in &state.seen {
        w.u64(s.seq);
        w.out.extend_from_slice(&s.rid);
        match &s.payload {
            Some(p) if include_payloads => {
                w.u8(1);
                w.blob(p);
            }
            _ => w.u8(0),
        }
    }
    w.u8(SECTION_COUNTERS);
    w.count(state.counters.len());
    for c in &state.counters {
        w.out.extend_from_slice(&c.device);
        w.u64(c.highest);
    }
    out
}

/// Decode a state plaintext. Accepts exactly version [`STATE_VERSION`] and a
/// fully consumed, correctly sectioned stream; anything else is `Error::Decode`
/// (a corruption signal that sends the bootstrap back to full replay).
pub fn decode_state(plain: &[u8]) -> Result<CheckpointState> {
    let mut r = Reader {
        input: plain,
        at: 0,
    };
    if r.u8()? != STATE_VERSION {
        return Err(Error::Invalid("checkpoint state version"));
    }
    if r.u32()? != REDUCER_VERSION {
        return Err(Error::Invalid("checkpoint reducer version"));
    }
    let seq = r.u64()?;
    let vault = r.id()?;
    let prefix = r.hash()?;
    let header_digest = r.hash()?;
    let mut state = CheckpointState {
        seq,
        vault,
        prefix,
        header_digest,
        nodes: Vec::new(),
        chunks: Vec::new(),
        seen: Vec::new(),
        counters: Vec::new(),
    };
    if r.u8()? != SECTION_NODES {
        return Err(Error::Decode);
    }
    let n = r.count(MIN_NODE_BYTES)?;
    state.nodes.reserve(n);
    for _ in 0..n {
        let id = r.id()?;
        let parent = r.id()?;
        let name = r.str()?;
        let display = r.str()?;
        let kind = match r.u8()? {
            1 => crate::NodeKind::Dir,
            2 => crate::NodeKind::File,
            _ => return Err(Error::Decode),
        };
        let mtime_ms = r.i64()?;
        let row_seq = r.u64()?;
        let created_seq = r.u64()?;
        let removed = bool_at_least(r.u8()?)?;
        let visible = bool_at_least(r.u8()?)?;
        let src = match r.u8()? {
            0 => None,
            1 => Some((r.u64()?, r.u32()?)),
            _ => return Err(Error::Decode),
        };
        let size = r.u64()?;
        let mime = r.str()?;
        let width = r.u32()?;
        let height = r.u32()?;
        let duration_ms = r.u64()?;
        let taken_at_ms = r.i64()?;
        let thumb = match r.u8()? {
            0 => None,
            1 => Some(r.hash()?),
            _ => return Err(Error::Decode),
        };
        state.nodes.push(CheckpointNode {
            id,
            parent,
            name,
            display,
            kind,
            mtime_ms,
            seq: row_seq,
            created_seq,
            removed,
            visible,
            src,
            size,
            mime,
            width,
            height,
            duration_ms,
            taken_at_ms,
            thumb,
        });
    }
    if r.u8()? != SECTION_CHUNKS {
        return Err(Error::Decode);
    }
    let n = r.count(MIN_CHUNK_BYTES)?;
    state.chunks.reserve(n);
    for _ in 0..n {
        let node = r.id()?;
        let idx = r.u32()?;
        let blob = r.hash()?;
        let plain_len = r.u64()?;
        state.chunks.push(CheckpointChunk {
            node,
            idx,
            blob,
            plain_len,
        });
    }
    if r.u8()? != SECTION_SEEN {
        return Err(Error::Decode);
    }
    let n = r.count(MIN_SEEN_BYTES)?;
    state.seen.reserve(n);
    for _ in 0..n {
        let seen_seq = r.u64()?;
        let rid = r.id()?;
        let payload = match r.u8()? {
            0 => None,
            1 => Some(r.bytes()?.to_vec()),
            _ => return Err(Error::Decode),
        };
        state.seen.push(CheckpointSeen {
            seq: seen_seq,
            rid,
            payload,
        });
    }
    if r.u8()? != SECTION_COUNTERS {
        return Err(Error::Decode);
    }
    let n = r.count(MIN_COUNTER_BYTES)?;
    state.counters.reserve(n);
    for _ in 0..n {
        let device = r.id()?;
        let highest = r.u64()?;
        state.counters.push(CheckpointCounter { device, highest });
    }
    r.done()?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> CheckpointKey {
        CheckpointKey::from_bytes(&[7; 32])
    }

    fn sample() -> CheckpointState {
        CheckpointState {
            seq: 12,
            vault: vault(),
            prefix: [0x11; 32],
            header_digest: digest(),
            nodes: vec![
                CheckpointNode {
                    id: [1; 16],
                    parent: [0; 16],
                    name: "Reports".into(),
                    display: "Reports".into(),
                    kind: crate::NodeKind::Dir,
                    mtime_ms: 1_000,
                    seq: 3,
                    created_seq: 1,
                    removed: false,
                    visible: true,
                    src: None,
                    size: 0,
                    mime: String::new(),
                    width: 0,
                    height: 0,
                    duration_ms: 0,
                    taken_at_ms: 0,
                    thumb: None,
                },
                CheckpointNode {
                    id: [2; 16],
                    parent: [1; 16],
                    name: "a.png \u{2728}".into(),
                    display: "a.png (2)".into(),
                    kind: crate::NodeKind::File,
                    mtime_ms: 2_000,
                    seq: 9,
                    created_seq: 5,
                    removed: false,
                    visible: true,
                    src: Some((9, 1)),
                    size: 4096,
                    mime: "image/png".into(),
                    width: 64,
                    height: 48,
                    duration_ms: 0,
                    taken_at_ms: 1_900,
                    thumb: Some([9; 32]),
                },
                CheckpointNode {
                    id: [3; 16],
                    parent: [1; 16],
                    name: "gone".into(),
                    display: "gone".into(),
                    kind: crate::NodeKind::File,
                    mtime_ms: 3_000,
                    seq: 11,
                    created_seq: 6,
                    removed: true,
                    visible: false,
                    src: Some((6, 0)),
                    size: 10,
                    mime: String::new(),
                    width: 0,
                    height: 0,
                    duration_ms: 0,
                    taken_at_ms: 0,
                    thumb: None,
                },
            ],
            chunks: vec![
                CheckpointChunk {
                    node: [2; 16],
                    idx: 0,
                    blob: [5; 32],
                    plain_len: 4096,
                },
                CheckpointChunk {
                    node: [3; 16],
                    idx: 0,
                    blob: [6; 32],
                    plain_len: 10,
                },
            ],
            seen: vec![
                CheckpointSeen {
                    seq: 9,
                    rid: [8; 16],
                    payload: Some(b"encrypted bytes".to_vec()),
                },
                CheckpointSeen {
                    seq: 10,
                    rid: [7; 16],
                    payload: None,
                },
            ],
            counters: vec![CheckpointCounter {
                device: [4; 16],
                highest: 11,
            }],
        }
    }

    fn vault() -> Id {
        [0x55; 16]
    }

    fn digest() -> Hash {
        [0xab; 32]
    }

    #[test]
    fn state_roundtrips_exactly() {
        let state = sample();
        assert_eq!(decode_state(&encode_state(&state)).unwrap(), state);
    }

    #[test]
    fn empty_state_roundtrips() {
        let state = CheckpointState {
            seq: 1,
            vault: [0x55; 16],
            prefix: prefix_initial(),
            header_digest: [0; 32],
            nodes: vec![],
            chunks: vec![],
            seen: vec![],
            counters: vec![],
        };
        assert_eq!(decode_state(&encode_state(&state)).unwrap(), state);
    }

    #[test]
    fn min_rows_bytes_is_a_tight_checked_lower_bound() {
        let mut empty = sample();
        (empty.nodes, empty.chunks, empty.seen, empty.counters) = (vec![], vec![], vec![], vec![]);
        assert_eq!(
            min_rows_bytes(0, 0, 0, 0),
            Some(encode_rows(&empty, false).len() as u64)
        );
        let s = sample();
        let n = |v: usize| v as u64;
        let min = min_rows_bytes(
            n(s.nodes.len()),
            n(s.chunks.len()),
            n(s.seen.len()),
            n(s.counters.len()),
        );
        assert!(min.unwrap() <= encode_rows(&s, false).len() as u64);
        assert_eq!(min_rows_bytes(u64::MAX, 0, 0, 0), None);
        assert_eq!(min_rows_bytes(0, 0, u64::MAX / 25, u64::MAX / 24), None);
        let payloads = s.seen.iter().filter_map(|r| r.payload.as_ref());
        assert_eq!(
            exact_rows_bytes(
                min.unwrap(),
                s.nodes
                    .iter()
                    .map(|r| n(r.name.len() + r.display.len() + r.mime.len()))
                    .sum(),
                n(s.nodes.iter().filter(|r| r.src.is_some()).count()),
                n(s.nodes.iter().filter(|r| r.thumb.is_some()).count()),
                n(payloads.clone().count()),
                payloads.map(|p| n(p.len())).sum(),
            ),
            Some((
                encode_rows(&s, false).len() as u64,
                encode_state(&s).len() as u64
            ))
        );
        assert_eq!(exact_rows_bytes(1, u64::MAX, 0, 0, 0, 0), None);
        assert_eq!(exact_rows_bytes(0, 0, 0, u64::MAX / 31, 0, 0), None);
        assert_eq!(exact_rows_bytes(0, 0, 0, 0, 1, u64::MAX - 3), None);
    }

    #[test]
    fn unknown_state_version_is_rejected() {
        let mut bytes = encode_state(&sample());
        bytes[0] = 2;
        assert!(matches!(
            decode_state(&bytes),
            Err(Error::Invalid("checkpoint state version"))
        ));
    }

    #[test]
    fn truncated_and_extended_plaintexts_are_decode_errors() {
        let full = encode_state(&sample());
        assert_eq!(decode_state(&full[..full.len() - 1]), Err(Error::Decode));
        let mut extended = full.clone();
        extended.push(0);
        assert_eq!(decode_state(&extended), Err(Error::Decode)); // trailing junk byte
        let mut cut = full.clone();
        cut.truncate(cut.len() / 2);
        assert_eq!(decode_state(&cut), Err(Error::Decode));
    }

    #[test]
    fn absurd_section_count_cannot_drive_an_allocation() {
        // version 1, reducer 1, seq 1, bindings, empty node section, then a
        // chunk count far beyond anything the remaining input could justify.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[STATE_VERSION]);
        bytes.extend_from_slice(&REDUCER_VERSION.to_be_bytes());
        bytes.extend_from_slice(&1u64.to_be_bytes());
        bytes.extend_from_slice(&vault());
        bytes.extend_from_slice(&prefix_initial());
        bytes.extend_from_slice(&digest());
        bytes.push(SECTION_NODES);
        bytes.extend_from_slice(&0u64.to_be_bytes());
        bytes.push(SECTION_CHUNKS);
        bytes.extend_from_slice(&u64::MAX.to_be_bytes());
        assert_eq!(decode_state(&bytes), Err(Error::Decode));
    }

    #[test]
    fn minimal_rows_decode_at_scale() {
        // Large real histories keep `seen` payloads only where a node still
        // references the record, so most rows are exactly the 25-byte minimum
        // (seq + rid + presence flag). A state of 300 such rows with a minimal
        // node row must decode exactly — the section-count guard must bound
        // allocations without over-estimating row sizes.
        let state = CheckpointState {
            seq: 300,
            vault: vault(),
            prefix: prefix_initial(),
            header_digest: digest(),
            nodes: vec![CheckpointNode {
                id: [1; 16],
                parent: [0; 16],
                name: "d".into(),
                display: "d".into(),
                kind: crate::NodeKind::Dir,
                mtime_ms: 0,
                seq: 300,
                created_seq: 1,
                removed: false,
                visible: true,
                src: None,
                size: 0,
                mime: String::new(),
                width: 0,
                height: 0,
                duration_ms: 0,
                taken_at_ms: 0,
                thumb: None,
            }],
            chunks: vec![],
            seen: (1..=300)
                .map(|i| CheckpointSeen {
                    seq: i,
                    rid: [i as u8; 16],
                    payload: None,
                })
                .collect(),
            counters: vec![],
        };
        assert_eq!(decode_state(&encode_state(&state)).unwrap(), state);
    }

    #[test]
    fn envelope_binds_every_input() {
        let state = encode_state(&sample());
        let sealed = seal(
            &key(),
            &envelope_aad(&vault(), 12, &digest(), &digest()),
            &state,
        )
        .unwrap();
        let opened = open(
            &key(),
            &envelope_aad(&vault(), 12, &digest(), &digest()),
            &sealed,
        )
        .unwrap();
        assert_eq!(&*opened, &state);
        // Every binding change must fail authentication.
        for aad in [
            envelope_aad(&[0; 16], 12, &digest(), &digest()),
            envelope_aad(&vault(), 13, &digest(), &digest()),
            envelope_aad(&vault(), 12, &[0; 32], &digest()),
            envelope_aad(&vault(), 12, &digest(), &[0; 32]),
        ] {
            assert_eq!(open(&key(), &aad, &sealed), Err(Error::Authentication));
        }
        let other = CheckpointKey::from_bytes(&[8; 32]);
        assert_eq!(
            open(
                &other,
                &envelope_aad(&vault(), 12, &digest(), &digest()),
                &sealed
            ),
            Err(Error::Authentication)
        );
    }

    #[test]
    fn prefix_chain_follows_the_contract_definition() {
        let d0 = prefix_initial();
        assert_eq!(&d0, blake3::hash(PREFIX_DOMAIN).as_bytes());
        let f1 = frame_bytes(1, &[1; 16], b"one");
        let d1 = prefix_next(&d0, &f1);
        let mut h = blake3::Hasher::new();
        h.update(&d0);
        h.update(&f1);
        assert_eq!(&d1, h.finalize().as_bytes());
        // The frame is the exact section 7 layout.
        assert_eq!(f1, {
            let mut f = Vec::new();
            f.extend_from_slice(&1u64.to_be_bytes());
            f.extend_from_slice(&3u32.to_be_bytes());
            f.extend_from_slice(&[1; 16]);
            f.extend_from_slice(b"one");
            f
        });
    }
}
