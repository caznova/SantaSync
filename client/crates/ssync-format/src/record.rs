//! Log records (FORMAT.md §5): prost messages written by hand and the record envelope.

use prost::{Message, bytes::Bytes, encoding, length_delimiter_len};
use zeroize::Zeroizing;

mod file_info_prost;

use crate::{Error, Id, LogKey, Result, crypto, crypto::FreshNonce};

const RECORD_AAD: &[u8] = b"sSync v1 log record";
/// Most ops a writer or reader accepts in one record.
pub const MAX_OPS_PER_RECORD: usize = 1000;
/// V1 writers retain the original 4 MiB plaintext budget.
pub const MAX_RECORD_PLAINTEXT_V1: usize = 4_194_304;
/// V2 writers may use a 6 MiB plaintext budget.
pub const MAX_RECORD_PLAINTEXT_V2: usize = 6_291_456;
/// Compatibility alias for existing v1 writer callers.
pub const MAX_RECORD_PLAINTEXT: usize = MAX_RECORD_PLAINTEXT_V1;
/// Largest record the server stores (8 MiB); larger input is rejected before decryption.
pub const MAX_RECORD_BYTES: usize = 8_388_608;

#[derive(Clone, PartialEq, Message)]
pub struct LogRecord {
    #[prost(bytes = "vec", tag = "1")]
    pub device_id: Vec<u8>,
    #[prost(uint64, tag = "2")]
    pub device_counter: u64,
    #[prost(int64, tag = "3")]
    pub created_at_ms: i64,
    #[prost(string, tag = "4")]
    pub device_name: String,
    #[prost(message, repeated, tag = "5")]
    pub ops: Vec<Op>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Op {
    #[prost(oneof = "op::Kind", tags = "1, 2")]
    pub kind: Option<op::Kind>,
}

pub mod op {
    // Kept unboxed so the type reads like the .proto; ops are short-lived.
    #[allow(clippy::large_enum_variant)]
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Kind {
        #[prost(message, tag = "1")]
        Put(super::PutNode),
        #[prost(message, tag = "2")]
        Remove(super::RemoveNode),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum NodeKind {
    Unspecified = 0,
    Dir = 1,
    File = 2,
}

#[derive(Clone, PartialEq, Message)]
pub struct PutNode {
    #[prost(bytes = "vec", tag = "1")]
    pub id: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub parent_id: Vec<u8>,
    #[prost(string, tag = "3")]
    pub name: String,
    /// Raw `NodeKind`; use `PutNode::kind()` / `set_kind()`.
    #[prost(enumeration = "NodeKind", tag = "4")]
    pub kind: i32,
    #[prost(int64, tag = "5")]
    pub mtime_ms: i64,
    #[prost(uint64, tag = "6")]
    pub base_seq: u64,
    #[prost(message, optional, tag = "7")]
    pub file: Option<FileInfo>,
}

#[derive(Clone, PartialEq, Message)]
pub struct RemoveNode {
    #[prost(bytes = "vec", tag = "1")]
    pub id: Vec<u8>,
    #[prost(uint64, tag = "2")]
    pub base_seq: u64,
}

/// One file version's manifest. Two shapes exist (FORMAT.md §5.4), told apart by `format_version`:
///
/// - **Legacy (v1)**, `format_version` 0 or 1: v1 `0x01` chunk blobs under `file_key` alone.
///   `key_slots` and `chunk_key_slots` MUST be empty; a non-empty slot field on a v1 entry is an
///   invalid op that the reducer skips and no writer seals. Construct one from its content
///   fields only: 32 random `file_key` bytes, `chunk_size` in the v1 reader range,
///   `chunk_ids` exactly `32 * ceil(size / chunk_size)` bytes, and the two slot fields empty.
/// - **V2**, `format_version` 2: v2 `0x02` chunk blobs; slot 0 is `file_key`, slot `k > 0` is
///   `key_slots[k - 1]`, and `chunk_key_slots[i]` names chunk `i`'s slot (an empty map means
///   slot 0 for every chunk).
///
/// A writer that re-publishes an unchanged version (rename, move) copies the authenticated
/// entry of the version it replaces field for field and seals the record with the writer the
/// entry's version calls for (`LogRecord::requires_v2_writer`). Never relabel: a v2 entry
/// written as v1 loses its slots and no chunk opens; a v1 entry written as v2 names `0x01`
/// blobs a v2 reader refuses.
///
/// `Debug` redacts `file_key` and `key_slots`; both are zeroized on drop.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
#[prost(prost_path = "file_info_prost")]
pub struct FileInfo {
    #[prost(uint64, tag = "1")]
    pub size: u64,
    #[prost(bytes = "vec", tag = "2")]
    pub content_hash: Vec<u8>,
    /// FK, 32 bytes. Secret: treat decoded records as key material.
    #[prost(bytes = "vec", tag = "3")]
    pub file_key: Vec<u8>,
    #[prost(uint32, tag = "4")]
    pub chunk_size: u32,
    #[prost(bytes = "vec", tag = "5")]
    pub chunk_ids: Vec<u8>,
    #[prost(message, optional, tag = "6")]
    pub thumb: Option<Thumb>,
    #[prost(message, optional, tag = "7")]
    pub media: Option<Media>,
    #[prost(uint32, tag = "8")]
    pub format_version: u32,
    #[prost(bytes = "vec", repeated, tag = "9")]
    pub key_slots: Vec<Vec<u8>>,
    #[prost(bytes = "vec", tag = "10")]
    pub chunk_key_slots: Vec<u8>,
    /// V3 variable chunk plaintext lengths (`format_version == 3`), one `u32` per chunk in
    /// `chunk_ids`, each in `1..=chunk_size`, summing to `size`. Empty in v1 and v2.
    #[prost(uint32, repeated, tag = "11")]
    pub chunk_lengths: Vec<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Thumb {
    #[prost(bytes = "vec", tag = "1")]
    pub blob_id: Vec<u8>,
    #[prost(uint32, tag = "2")]
    pub width: u32,
    #[prost(uint32, tag = "3")]
    pub height: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct Media {
    #[prost(string, tag = "1")]
    pub mime: String,
    #[prost(uint32, tag = "2")]
    pub width: u32,
    #[prost(uint32, tag = "3")]
    pub height: u32,
    #[prost(uint64, tag = "4")]
    pub duration_ms: u64,
    #[prost(int64, tag = "5")]
    pub taken_at_ms: i64,
}

impl PutNode {
    pub(crate) fn content_hash(&self) -> Option<&[u8]> {
        self.file.as_ref().map(|f| f.content_hash.as_slice())
    }
}

impl Op {
    pub fn put(put: PutNode) -> Self {
        Self {
            kind: Some(op::Kind::Put(put)),
        }
    }

    pub fn remove(id: Id, base_seq: u64) -> Self {
        Self {
            kind: Some(op::Kind::Remove(RemoveNode {
                id: id.to_vec(),
                base_seq,
            })),
        }
    }
}

impl Drop for FileInfo {
    fn drop(&mut self) {
        self.wipe_keys();
    }
}

impl std::fmt::Debug for FileInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileInfo")
            .field("size", &self.size)
            .field("content_hash", &hex::encode(&self.content_hash))
            .field("file_key", &"[REDACTED]")
            .field("format_version", &self.format_version)
            .field(
                "key_slots",
                &format_args!("[{} REDACTED]", self.key_slots.len()),
            )
            .field("chunk_size", &self.chunk_size)
            .field("chunk_ids", &format_args!("{} bytes", self.chunk_ids.len()))
            .field("chunk_lengths_len", &self.chunk_lengths.len())
            .field("thumb", &self.thumb)
            .field("media", &self.media)
            .finish()
    }
}

impl FileInfo {
    pub const MAX_KEY_SLOTS: usize = 16;

    fn wipe_keys(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.file_key);
        zeroize::Zeroize::zeroize(&mut self.key_slots);
    }

    pub fn is_v2(&self) -> bool {
        self.format_version == 2
    }

    pub fn is_v3(&self) -> bool {
        self.format_version == 3
    }

    /// True when the entry uses the v2+ (`0x02`) chunk envelope, key-slot table, and v2 record budget.
    pub fn uses_v2_envelope(&self) -> bool {
        matches!(self.format_version, 2 | 3)
    }

    /// Number of chunks described by this manifest under its `format_version`.
    pub fn chunk_count(&self) -> crate::Result<u64> {
        match self.format_version {
            0..=2 => crate::blob::chunk_count_for_version(
                self.size,
                self.chunk_size,
                self.format_version,
            ),
            3 => {
                crate::blob::check_chunk_size_for_version(self.chunk_size, 3)?;
                if (self.size == 0) != self.chunk_lengths.is_empty() {
                    return Err(Error::Invalid("chunk lengths"));
                }
                Ok(self.chunk_lengths.len() as u64)
            }
            _ => Err(Error::Invalid("format version")),
        }
    }

    /// Expected plaintext byte length of chunk `index` under `format_version`.
    pub fn chunk_len(&self, index: u64) -> crate::Result<usize> {
        match self.format_version {
            0..=2 => crate::blob::chunk_len_for_version(
                self.size,
                self.chunk_size,
                index,
                self.format_version,
            ),
            3 => {
                crate::blob::check_chunk_size_for_version(self.chunk_size, 3)?;
                let idx = usize::try_from(index).map_err(|_| Error::Invalid("chunk index"))?;
                let &len = self
                    .chunk_lengths
                    .get(idx)
                    .ok_or(Error::Invalid("chunk index"))?;
                if !(1..=self.chunk_size).contains(&len) {
                    return Err(Error::Invalid("chunk length"));
                }
                Ok(len as usize)
            }
            _ => Err(Error::Invalid("format version")),
        }
    }

    /// Maximum stored ciphertext size of chunk `index` under `format_version`.
    pub fn max_chunk_blob_len(&self, index: u64) -> crate::Result<u64> {
        let len = self.chunk_len(index)? as u64;
        let overhead = if self.uses_v2_envelope() {
            crate::blob::CHUNK_V2_OVERHEAD
        } else {
            crate::blob::ENVELOPE_OVERHEAD
        };
        Ok(len + overhead as u64)
    }

    /// Plaintext `[start, end)` range of chunk `index` under `format_version`.
    pub fn chunk_byte_range(&self, index: u64) -> crate::Result<std::ops::Range<u64>> {
        match self.format_version {
            0..=2 => crate::blob::chunk_byte_range_for_version(
                self.size,
                self.chunk_size,
                index,
                self.format_version,
            ),
            3 => {
                let len = self.chunk_len(index)? as u64;
                let idx = index as usize;
                let mut start = 0u64;
                for &prev in &self.chunk_lengths[..idx] {
                    start = start
                        .checked_add(u64::from(prev))
                        .ok_or(Error::Invalid("chunk lengths"))?;
                }
                Ok(start..start + len)
            }
            _ => Err(Error::Invalid("format version")),
        }
    }

    /// Returns `(chunk_index, chunk_byte_range)` pairs intersecting `[offset, offset + len)`.
    pub fn chunks_with_ranges(
        &self,
        offset: u64,
        len: u64,
    ) -> crate::Result<Vec<(u64, std::ops::Range<u64>)>> {
        match self.format_version {
            0..=2 => {
                let indices = crate::blob::chunks_for_range_for_version(
                    self.size,
                    self.chunk_size,
                    offset,
                    len,
                    self.format_version,
                )?;
                let mut out = Vec::with_capacity((indices.end - indices.start) as usize);
                for i in indices {
                    let r = crate::blob::chunk_byte_range_for_version(
                        self.size,
                        self.chunk_size,
                        i,
                        self.format_version,
                    )?;
                    out.push((i, r));
                }
                Ok(out)
            }
            3 => {
                crate::blob::check_chunk_size_for_version(self.chunk_size, 3)?;
                let end = offset.saturating_add(len).min(self.size);
                if offset >= end {
                    return Ok(Vec::new());
                }
                let mut out = Vec::new();
                let mut pos = 0u64;
                for (idx, &clen) in self.chunk_lengths.iter().enumerate() {
                    if !(1..=self.chunk_size).contains(&clen) {
                        return Err(Error::Invalid("chunk length"));
                    }
                    let next = pos
                        .checked_add(u64::from(clen))
                        .ok_or(Error::Invalid("chunk lengths"))?;
                    if next > offset && pos < end {
                        out.push((idx as u64, pos..next));
                    }
                    pos = next;
                    if pos >= end {
                        break;
                    }
                }
                Ok(out)
            }
            _ => Err(Error::Invalid("format version")),
        }
    }

    /// Enforces writer size, chunk-count, and single-blob framing limits for this entry.
    pub fn check_writer_limits(&self, blob_16m_framed: Option<bool>) -> crate::Result<usize> {
        match self.format_version {
            0 | 1 => {
                crate::blob::writer_chunk_count(self.size, self.chunk_size)?;
                Ok(crate::blob::MAX_FILE_CHUNKS)
            }
            2 => {
                let framed =
                    blob_16m_framed.ok_or(Error::Invalid("record: v2 writer required"))?;
                crate::blob::writer_chunk_count_v2(self.size, self.chunk_size, framed)?;
                Ok(crate::blob::MAX_FILE_CHUNKS_V2)
            }
            3 => {
                let framed =
                    blob_16m_framed.ok_or(Error::Invalid("record: v2 writer required"))?;
                crate::blob::writer_check_v3(
                    self.size,
                    self.chunk_size,
                    &self.chunk_lengths,
                    framed,
                )?;
                Ok(crate::blob::MAX_FILE_CHUNKS_V2)
            }
            _ => Err(Error::InvalidOp(crate::index::InvalidOp::FormatVersion)),
        }
    }

    pub fn key_for_chunk(&self, index: u64) -> Option<crate::FileKey> {
        let i = usize::try_from(index).ok()?;
        if i >= self.chunk_id_count() {
            return None;
        }
        let slot = if self.chunk_key_slots.is_empty() {
            0
        } else {
            usize::from(*self.chunk_key_slots.get(i)?)
        };
        match slot {
            0 => self.file_key(),
            1..=Self::MAX_KEY_SLOTS => Some(crate::FileKey::from_bytes(
                self.key_slots.get(slot - 1)?.as_slice().try_into().ok()?,
            )),
            _ => None,
        }
    }

    /// The two count-based full re-key triggers of FORMAT.md §5.4 (base has 16 extra slots, or
    /// more than half the chunks changed). Not a complete policy: `delta::plan_delta` also
    /// enforces opt-in, the 8 MiB minimum, a same-node v2 base and fingerprint provenance.
    pub fn should_rekey_compact(
        existing_extra_slots: usize,
        changed_chunks: usize,
        total_chunks: usize,
    ) -> bool {
        existing_extra_slots >= Self::MAX_KEY_SLOTS
            || (total_chunks != 0 && changed_chunks > total_chunks / 2)
    }

    /// The file key, if `file_key` is exactly 32 bytes.
    pub fn file_key(&self) -> Option<crate::FileKey> {
        let bytes: &[u8; 32] = self.file_key.as_slice().try_into().ok()?;
        Some(crate::FileKey::from_bytes(bytes))
    }

    /// Number of chunk ids held (`chunk_ids.len() / 32`).
    pub fn chunk_id_count(&self) -> usize {
        self.chunk_ids.len() / 32
    }

    /// Blob id of chunk `index`, if `chunk_ids` holds it.
    pub fn chunk_id(&self, index: u64) -> Option<[u8; 32]> {
        let start = usize::try_from(index).ok()?.checked_mul(32)?;
        self.chunk_ids
            .get(start..start.checked_add(32)?)?
            .try_into()
            .ok()
    }
}

fn record_aad(vault_id: &Id, record_id: &Id) -> [u8; 51] {
    let mut aad = [0; 51];
    aad[..19].copy_from_slice(RECORD_AAD);
    aad[19..35].copy_from_slice(vault_id);
    aad[35..].copy_from_slice(record_id);
    aad
}

// Mirror the prost schema, but check every length sum before encoding or allocating.
fn checked_len_add(total: &mut usize, len: usize) -> Option<()> {
    *total = total.checked_add(len)?;
    Some(())
}

fn checked_field_len(total: &mut usize, tag: u32, len: usize) -> Option<()> {
    checked_len_add(total, encoding::key_len(tag))?;
    checked_len_add(total, length_delimiter_len(len))?;
    checked_len_add(total, len)
}

fn checked_bytes_field(total: &mut usize, tag: u32, len: usize) -> Option<()> {
    if len != 0 {
        checked_field_len(total, tag, len)?;
    }
    Some(())
}

fn checked_uint_field(total: &mut usize, tag: u32, value: u64) -> Option<()> {
    if value != 0 {
        checked_len_add(total, encoding::key_len(tag))?;
        checked_len_add(total, encoding::encoded_len_varint(value))?;
    }
    Some(())
}

fn checked_int_field(total: &mut usize, tag: u32, value: i64) -> Option<()> {
    checked_uint_field(total, tag, value as u64)
}

fn checked_file_len(file: &FileInfo) -> Option<usize> {
    let mut n = 0;
    checked_uint_field(&mut n, 1, file.size)?;
    checked_bytes_field(&mut n, 2, file.content_hash.len())?;
    checked_bytes_field(&mut n, 3, file.file_key.len())?;
    checked_uint_field(&mut n, 4, u64::from(file.chunk_size))?;
    checked_bytes_field(&mut n, 5, file.chunk_ids.len())?;
    if let Some(thumb) = &file.thumb {
        let mut t = 0;
        checked_bytes_field(&mut t, 1, thumb.blob_id.len())?;
        checked_uint_field(&mut t, 2, u64::from(thumb.width))?;
        checked_uint_field(&mut t, 3, u64::from(thumb.height))?;
        checked_field_len(&mut n, 6, t)?;
    }
    if let Some(media) = &file.media {
        let mut m = 0;
        checked_bytes_field(&mut m, 1, media.mime.len())?;
        checked_uint_field(&mut m, 2, u64::from(media.width))?;
        checked_uint_field(&mut m, 3, u64::from(media.height))?;
        checked_uint_field(&mut m, 4, media.duration_ms)?;
        checked_int_field(&mut m, 5, media.taken_at_ms)?;
        checked_field_len(&mut n, 7, m)?;
    }
    checked_uint_field(&mut n, 8, u64::from(file.format_version))?;
    for key in &file.key_slots {
        checked_field_len(&mut n, 9, key.len())?;
    }
    checked_bytes_field(&mut n, 10, file.chunk_key_slots.len())?;
    if !file.chunk_lengths.is_empty() {
        let mut body = 0usize;
        for &len in &file.chunk_lengths {
            checked_len_add(&mut body, encoding::encoded_len_varint(u64::from(len)))?;
        }
        checked_field_len(&mut n, 11, body)?;
    }
    Some(n)
}

fn checked_put_len(put: &PutNode) -> Option<usize> {
    let mut n = 0;
    checked_bytes_field(&mut n, 1, put.id.len())?;
    checked_bytes_field(&mut n, 2, put.parent_id.len())?;
    checked_bytes_field(&mut n, 3, put.name.len())?;
    let kind = i64::from(put.kind);
    checked_int_field(&mut n, 4, kind)?;
    checked_int_field(&mut n, 5, put.mtime_ms)?;
    checked_uint_field(&mut n, 6, put.base_seq)?;
    if let Some(file) = &put.file {
        checked_field_len(&mut n, 7, checked_file_len(file)?)?;
    }
    Some(n)
}

fn checked_op_len(op: &Op) -> Option<usize> {
    let (tag, len) = match &op.kind {
        Some(op::Kind::Put(put)) => (1, checked_put_len(put)?),
        Some(op::Kind::Remove(remove)) => {
            let mut n = 0;
            checked_bytes_field(&mut n, 1, remove.id.len())?;
            checked_uint_field(&mut n, 2, remove.base_seq)?;
            (2, n)
        }
        None => return Some(0),
    };
    let mut n = 0;
    checked_field_len(&mut n, tag, len)?;
    Some(n)
}

/// Checked protobuf encoded length, used before allocating the plaintext buffer.
pub fn checked_encoded_len(record: &LogRecord) -> Option<usize> {
    let mut n = 0;
    checked_bytes_field(&mut n, 1, record.device_id.len())?;
    checked_uint_field(&mut n, 2, record.device_counter)?;
    checked_int_field(&mut n, 3, record.created_at_ms)?;
    checked_bytes_field(&mut n, 4, record.device_name.len())?;
    for op in &record.ops {
        checked_field_len(&mut n, 5, checked_op_len(op)?)?;
    }
    Some(n)
}

fn check_op_count(count: usize) -> Result<()> {
    if count > MAX_OPS_PER_RECORD {
        return Err(Error::Invalid("record: too many ops"));
    }
    Ok(())
}

impl LogRecord {
    pub(crate) fn check_shape(&self) -> Result<()> {
        check_op_count(self.ops.len())?;
        if self.device_id.len() != 16 {
            return Err(Error::Invalid("record: invalid device id length"));
        }
        Ok(())
    }

    /// Whether any op re-publishes a v2 file entry (`format_version == 2`). Such a record
    /// must be sealed by `seal_record_v2` under the server's `blob_16m_framed` capability:
    /// `seal_record` refuses every v2 entry, and a v1 budget cannot hold the largest v2
    /// manifests. A record without one keeps the v1 writer limits whatever it is sealed with.
    pub fn requires_v2_writer(&self) -> bool {
        self.ops.iter().any(|op| {
            matches!(&op.kind, Some(op::Kind::Put(put)) if put.file.as_ref().is_some_and(FileInfo::uses_v2_envelope))
        })
    }
}

/// Encodes and encrypts a record under v1 writer limits. Use `seal_record_v2` for v2 files.
pub fn seal_record(
    key: &LogKey,
    vault_id: &Id,
    record_id: &Id,
    record: &LogRecord,
) -> Result<Vec<u8>> {
    seal_record_with(key, vault_id, record_id, record, FreshNonce::new()?)
}

/// Uses the v2 writer budget, even for metadata-only records, without changing the envelope.
/// `blob_16m_framed` is negotiated wire support, not permission to write v2 for older clients.
pub fn seal_record_v2(
    key: &LogKey,
    vault_id: &Id,
    record_id: &Id,
    record: &LogRecord,
    blob_16m_framed: bool,
) -> Result<Vec<u8>> {
    seal_record_with_policy(
        key,
        vault_id,
        record_id,
        record,
        FreshNonce::new()?,
        Some(blob_16m_framed),
    )
}

pub(crate) fn seal_record_with(
    key: &LogKey,
    vault_id: &Id,
    record_id: &Id,
    record: &LogRecord,
    nonce: FreshNonce,
) -> Result<Vec<u8>> {
    seal_record_with_policy(key, vault_id, record_id, record, nonce, None)
}

fn seal_record_with_policy(
    key: &LogKey,
    vault_id: &Id,
    record_id: &Id,
    record: &LogRecord,
    nonce: FreshNonce,
    v2_framed: Option<bool>,
) -> Result<Vec<u8>> {
    record.check_shape()?;
    let mut facts = crate::index::RecordFacts::default();
    for op in &record.ops {
        // Over-limit files/lists are FileTooLarge even if their manifests are inconsistent.
        if let Some(op::Kind::Put(put)) = &op.kind
            && let Some(file) = &put.file
        {
            let id_cap = file.check_writer_limits(v2_framed)?;
            if file.chunk_ids.len() > 32 * id_cap {
                return Err(Error::FileTooLarge);
            }
        }
        facts.check(op).map_err(|why| match why {
            // Preserve the established errors for invalid names and in-limit manifests.
            crate::index::InvalidOp::Name => Error::Invalid("name"),
            crate::index::InvalidOp::ChunkIdsLength => Error::Invalid("file: chunk id list length"),
            why => Error::InvalidOp(why),
        })?;
    }
    let len =
        checked_encoded_len(record).ok_or(Error::Invalid("record: encoded length overflow"))?;
    let limit = if v2_framed.is_some() {
        MAX_RECORD_PLAINTEXT_V2
    } else {
        MAX_RECORD_PLAINTEXT_V1
    };
    if len > limit {
        return Err(Error::Invalid("record: plaintext too large"));
    }
    facts.finish(record)?;
    let mut plain = Zeroizing::new(Vec::with_capacity(len));
    record.encode_raw(&mut *plain);
    crypto::seal_frame(
        key.as_bytes(),
        nonce,
        &record_aad(vault_id, record_id),
        &plain,
    )
}

// Walk only the top-level wire keys. In particular, skip each length-delimited op in O(1)
// without instantiating Op. prost handles bounds, unknown wire types and group recursion.
fn preflight(mut wire: &[u8]) -> Result<()> {
    let mut ops = 0;
    while !wire.is_empty() {
        let (tag, ty) = encoding::decode_key(&mut wire).map_err(|_| Error::Decode)?;
        if tag == 5 {
            ops += 1;
            if ty != encoding::WireType::LengthDelimited || check_op_count(ops).is_err() {
                return Err(Error::Decode);
            }
        }
        encoding::skip_field(ty, tag, &mut wire, Default::default()).map_err(|_| Error::Decode)?;
    }
    Ok(())
}

/// Authenticates, decrypts and decodes a record. `Error::Authentication` / `Error::Invalid` for
/// tampering or a wrong key, `Error::Decode` when authenticated bytes are not a `LogRecord`.
/// Either way the caller skips the whole record (FORMAT.md §5.2).
pub fn open_record(key: &LogKey, vault_id: &Id, record_id: &Id, bytes: &[u8]) -> Result<LogRecord> {
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(Error::Invalid("record length"));
    }
    let plain = Zeroizing::new(crypto::open_frame(
        key.as_bytes(),
        &record_aad(vault_id, record_id),
        bytes,
    )?);
    preflight(&plain)?;
    // Standard prost bytes fields can slice this allocation without an intermediate copy.
    // FileInfo's bytes merge copies directly to its destination even for a borrowed input.
    let record = LogRecord::decode(Bytes::from_owner(plain)).map_err(|_| Error::Decode)?;
    record.check_shape().map_err(|_| Error::Decode)?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_raw(plain: &[u8]) -> Result<LogRecord> {
        let key = LogKey::from_bytes(&[7; 32]);
        let (vault, id) = ([3; 16], [5; 16]);
        let sealed = crypto::seal_frame(
            key.as_bytes(),
            FreshNonce::new()?,
            &record_aad(&vault, &id),
            plain,
        )?;
        open_record(&key, &vault, &id, &sealed)
    }

    #[test]
    fn preflight_counts_only_top_level_ops_and_rejects_over_limit() {
        let mut plain = LogRecord {
            device_id: vec![1; 16],
            ..Default::default()
        }
        .encode_to_vec();
        // Unknown length-delimited field containing bytes that look like two more empty ops.
        plain.extend_from_slice(&[0x32, 4, 0x2a, 0, 0x2a, 0]);
        for _ in 0..MAX_OPS_PER_RECORD {
            plain.extend_from_slice(&[0x2a, 0]);
        }
        assert_eq!(open_raw(&plain).unwrap().ops.len(), MAX_OPS_PER_RECORD);
        plain.extend_from_slice(&[0x2a, 0]);
        assert_eq!(preflight(&plain), Err(Error::Decode));
        assert_eq!(open_raw(&plain), Err(Error::Decode));
        assert_eq!(open_raw(&[0x2a, 2, 0]), Err(Error::Decode));
    }

    #[test]
    fn writer_and_reader_have_distinct_plaintext_limits() {
        let key = LogKey::from_bytes(&[7; 32]);
        let mut record = LogRecord {
            device_id: vec![1; 16],
            ..Default::default()
        };
        // At these sizes the device_name length varint uses four bytes.
        let overhead = record.encoded_len() + 1 + 4;
        record.device_name = "x".repeat(MAX_RECORD_PLAINTEXT - overhead);
        assert_eq!(record.encoded_len(), MAX_RECORD_PLAINTEXT);
        let (vault, id) = ([3; 16], [5; 16]);
        assert!(seal_record(&key, &vault, &id, &record).is_ok());
        record.device_name.push('x');
        assert_eq!(
            seal_record(&key, &vault, &id, &record),
            Err(Error::Invalid("record: plaintext too large"))
        );
        assert!(seal_record_v2(&key, &vault, &id, &record, false).is_ok());

        let max = MAX_RECORD_BYTES - crate::blob::ENVELOPE_OVERHEAD;
        record.device_name = "y".repeat(max - overhead);
        assert_eq!(record.encoded_len(), max);
        assert_eq!(open_raw(&record.encode_to_vec()).unwrap(), record);
        record.device_name.push('y');
        assert_eq!(
            open_raw(&record.encode_to_vec()),
            Err(Error::Invalid("record length"))
        );
    }

    #[test]
    fn checked_size_matches_prost_with_default_and_nondefault_nested_fields() {
        let mut record = crate::vectors::sample_record();
        record
            .ops
            .extend([Op::default(), Op::remove([1; 16], u64::MAX)]);
        let Some(op::Kind::Put(put)) = &mut record.ops[1].kind else {
            panic!("expected a put in the sample record");
        };
        put.kind = -1;
        put.mtime_ms = i64::MIN;
        let file = put.file.as_mut().unwrap();
        file.thumb = Some(Thumb::default());
        file.media = Some(Media {
            mime: "x".repeat(128),
            width: u32::MAX,
            height: 128,
            duration_ms: u64::MAX,
            taken_at_ms: -1,
        });
        file.key_slots = vec![vec![], vec![1; 32]];
        assert_eq!(checked_encoded_len(&record), Some(record.encoded_len()));
        assert_eq!(checked_field_len(&mut 0, 1, usize::MAX), None);
    }

    #[test]
    fn reader_accepts_file_entries_above_writer_caps() {
        for (format_version, chunks, chunk_size) in [(0, 128_001, 4 << 20), (2, 131_073, 16 << 20)]
        {
            let record = LogRecord {
                device_id: vec![1; 16],
                ops: vec![Op::put(PutNode {
                    id: vec![2; 16],
                    parent_id: crate::ROOT_ID.to_vec(),
                    name: "large".into(),
                    kind: NodeKind::File as i32,
                    file: Some(FileInfo {
                        format_version,
                        key_slots: Vec::new(),
                        chunk_key_slots: Vec::new(),
                        size: chunks as u64 * u64::from(chunk_size),
                        content_hash: vec![3; 32],
                        file_key: vec![4; 32],
                        chunk_size,
                        chunk_ids: vec![5; chunks * 32],
                        thumb: None,
                        media: None,
                     chunk_lengths: Vec::new() }),
                    ..Default::default()
                })],
                ..Default::default()
            };
            // The v2 record budget does not lift either version's file cap.
            assert_eq!(
                seal_record_v2(
                    &LogKey::from_bytes(&[7; 32]),
                    &[3; 16],
                    &[5; 16],
                    &record,
                    true
                ),
                Err(Error::FileTooLarge)
            );
            // Frame the incoming protobuf directly, bypassing local writer policy.
            let opened = open_raw(&record.encode_to_vec()).unwrap();
            let outcomes = crate::apply_record(&mut crate::MemoryStore::new(), 1, &opened).unwrap();
            assert!(matches!(
                &outcomes[..],
                [crate::index::OpOutcome::Created { .. }]
            ));
        }
    }

    #[test]
    fn invalid_device_id_rejects_entire_authenticated_record() {
        let mut rec = crate::vectors::sample_record();
        for len in [0, 15, 17] {
            rec.device_id.resize(len, 1);
            assert_eq!(open_raw(&rec.encode_to_vec()), Err(Error::Decode));
        }
    }

    #[test]
    fn merged_file_keys_preserve_protobuf_last_value_rule() {
        let mut wire = Zeroizing::new(Vec::new());
        for key in [vec![1; 32], vec![2; 80], vec![3; 32]] {
            encoding::bytes::encode(3, &key, &mut *wire);
        }
        let file = FileInfo::decode(Bytes::from_owner(wire)).unwrap();
        assert_eq!(file.file_key, [3; 32]);
    }

    /// Only a v2 entry makes a record a v2 writer record; directories, removes and legacy
    /// entries of either spelling do not, wherever they sit in the record.
    #[test]
    fn only_a_v2_entry_requires_the_v2_writer() {
        let mut record = crate::vectors::sample_record();
        assert!(!record.requires_v2_writer());
        fn file(format_version: u32) -> Option<FileInfo> {
            Some(FileInfo {
                format_version,
                size: 3,
                content_hash: vec![0; 32],
                file_key: vec![0; 32],
                chunk_size: crate::blob::MIN_CHUNK_SIZE,
                chunk_ids: vec![0; 32],
                thumb: None,
                media: None,
                key_slots: Vec::new(),
                chunk_key_slots: Vec::new(),
             chunk_lengths: Vec::new() })
        }
        fn put(id: u8, name: &str, kind: NodeKind, file: Option<FileInfo>) -> Op {
            Op::put(PutNode {
                id: vec![id; 16],
                parent_id: crate::ROOT_ID.to_vec(),
                name: name.into(),
                kind: kind as i32,
                file,
                ..Default::default()
            })
        }
        for format_version in [0, 1] {
            record
                .ops
                .push(put(7, "legacy", NodeKind::File, file(format_version)));
            assert!(!record.requires_v2_writer(), "version {format_version}");
        }
        record.ops.push(Op::remove([8; 16], 0));
        record.ops.push(put(9, "dir", NodeKind::Dir, None));
        assert!(!record.requires_v2_writer());
        record.ops.push(put(10, "v2", NodeKind::File, file(2)));
        assert!(record.requires_v2_writer());
        record.ops.remove(record.ops.len() - 1);
        assert!(!record.requires_v2_writer());
    }
}
