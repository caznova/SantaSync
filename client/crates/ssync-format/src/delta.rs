//! Same-file delta overwrite policy for v2 entries (FORMAT.md §1, §5.4).
//!
//! Pure policy: the caller supplies the authenticated base version, its cached plaintext chunk
//! fingerprints and the new file's fingerprints. Fingerprints are kept only in SQLCipher
//! `store.db` under `K_local`, keyed by `(node_id, node_seq)`; they are never sent to the server,
//! put in a log record or stored in a sidecar. This module refuses fingerprints whose key does not
//! name the base version and builds the v2 `FileInfo` for a delta overwrite.

use crate::{
    Error, Hash, Id, Result,
    blob::{chunk_count_for_version, chunk_len_for_version},
    record::FileInfo,
};

/// Smallest file eligible for delta overwrite (8 MiB).
pub const MIN_DELTA_FILE_SIZE: u64 = 8_388_608;

/// Cache key of a chunk-fingerprint list: the node and the seq of the version it describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FingerprintKey {
    pub node_id: Id,
    pub node_seq: u64,
}

/// The authenticated version of the node being overwritten.
#[derive(Clone, Copy, PartialEq)]
pub struct DeltaBase<'a> {
    pub key: FingerprintKey,
    pub file: &'a FileInfo,
}

/// The new content to be written over the base version.
#[derive(Clone, Copy, PartialEq)]
pub struct DeltaTarget<'a> {
    pub node_id: Id,
    pub size: u64,
    pub chunk_size: u32,
    /// Whole-file plaintext hash to publish in the new entry.
    pub content_hash: Hash,
    /// One plaintext fingerprint per chunk of the new content.
    pub fingerprints: &'a [Hash],
}

/// Validated reuse decisions and the immutable inputs they authorize.
pub struct DeltaPlan<'a> {
    base: DeltaBase<'a>,
    target: DeltaTarget<'a>,
    reuse: Vec<Option<u64>>,
}

impl DeltaPlan<'_> {
    /// `Some(index)` reuses the base chunk; `None` requires a fresh upload.
    pub fn reuse(&self) -> &[Option<u64>] {
        &self.reuse
    }
}

/// Why a writer must fully re-key (FORMAT.md §5.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RekeyReason {
    /// The user's delta toggle is off.
    DeltaDisabled,
    /// No authenticated base version, or the target is a different node.
    NoSameNodeBase,
    /// The base entry is v1 (or not a valid v2 manifest): v1 chunks are never reused as v2.
    BaseNotV2,
    /// The new file is smaller than 8 MiB.
    TooSmall,
    /// The base entry already has 16 extra key slots.
    SlotsFull,
    /// The cached fingerprints do not describe the base version.
    StaleFingerprints,
    /// More than half of the new file's chunks changed.
    TooManyChanged,
    /// The new content's chunk size or fingerprint count is not a valid v2 layout.
    NewLayout,
}

/// Plaintext BLAKE3 fingerprint of one chunk. Store only under `K_local` (see module docs).
pub fn chunk_fingerprint(plain: &[u8]) -> Hash {
    *blake3::hash(plain).as_bytes()
}

/// Delta overwrite decision for writing `target` over `base` (FORMAT.md §5.4). `cached` is the
/// fingerprint list read from the local store together with the key it was stored under.
/// Returns the per-chunk reuse plan (`Some(base_index)` = reuse unchanged chunk) or the reason the
/// writer must instead fully re-key (fresh `file_key`, both slot fields cleared, no old ids).
pub fn plan_delta<'a>(
    delta_enabled: bool,
    target: DeltaTarget<'a>,
    base: Option<DeltaBase<'a>>,
    cached: (FingerprintKey, &[Hash]),
) -> std::result::Result<DeltaPlan<'a>, RekeyReason> {
    let (cached_key, base_fingerprints) = cached;
    let (new_size, new_chunk_size, new_fingerprints) =
        (target.size, target.chunk_size, target.fingerprints);
    if !delta_enabled {
        return Err(RekeyReason::DeltaDisabled);
    }
    let base = base
        .filter(|b| b.key.node_id == target.node_id)
        .ok_or(RekeyReason::NoSameNodeBase)?;
    let file = base.file;
    let base_count = chunk_count_for_version(file.size, file.chunk_size, 2)
        .map_err(|_| RekeyReason::BaseNotV2)?;
    if !file.is_v2() || crate::index::validate_file(file).is_err() || file.file_key().is_none() {
        return Err(RekeyReason::BaseNotV2);
    }
    if new_size < MIN_DELTA_FILE_SIZE {
        return Err(RekeyReason::TooSmall);
    }
    if file.key_slots.len() >= FileInfo::MAX_KEY_SLOTS {
        return Err(RekeyReason::SlotsFull);
    }
    if cached_key != base.key || base_fingerprints.len() as u64 != base_count {
        return Err(RekeyReason::StaleFingerprints);
    }
    let new_count =
        chunk_count_for_version(new_size, new_chunk_size, 2).map_err(|_| RekeyReason::NewLayout)?;
    if new_fingerprints.len() as u64 != new_count {
        return Err(RekeyReason::NewLayout);
    }
    // Reuse only the same index: v2 AAD binds neither index nor size, but the reused chunk
    // must have the expected length of the new entry.
    let plan: Vec<Option<u64>> = (0..new_count)
        .map(|i| {
            let same = base_fingerprints.get(i as usize) == new_fingerprints.get(i as usize);
            let len_ok = chunk_len_for_version(file.size, file.chunk_size, i, 2).ok()
                == chunk_len_for_version(new_size, new_chunk_size, i, 2).ok();
            (same && len_ok).then_some(i)
        })
        .collect();
    let changed = plan.iter().filter(|p| p.is_none()).count();
    if FileInfo::should_rekey_compact(file.key_slots.len(), changed, plan.len()) {
        return Err(RekeyReason::TooManyChanged);
    }
    Ok(DeltaPlan {
        base,
        target,
        reuse: plan,
    })
}

/// Builds the delta `FileInfo`. `plan` comes from `plan_delta`; `new_chunk_ids[i]` is the id of
/// the freshly uploaded chunk `i` (encrypted under `fresh_key` with a fresh nonce) and is ignored
/// for reused chunks, which keep the base `(blob_id, key slot)`. `fresh_key` is appended to
/// `key_slots`; slot 0 stays the base `file_key`.
pub fn build_delta_entry(
    base: DeltaBase<'_>,
    target: DeltaTarget<'_>,
    plan: &DeltaPlan<'_>,
    new_chunk_ids: &[Option<Hash>],
    fresh_key: &crate::FileKey,
) -> Result<FileInfo> {
    if base != plan.base || target != plan.target {
        return Err(Error::Invalid("delta plan mismatch"));
    }
    let base = base.file;
    let (new_size, new_chunk_size, content_hash) =
        (target.size, target.chunk_size, target.content_hash);
    let plan = plan.reuse();
    if new_chunk_ids.len() != plan.len() {
        return Err(Error::Invalid("delta entry"));
    }
    let new_slot =
        u8::try_from(base.key_slots.len() + 1).map_err(|_| Error::Invalid("delta entry"))?;
    let mut chunk_ids = Vec::with_capacity(plan.len() * 32);
    let mut chunk_key_slots = Vec::with_capacity(plan.len());
    for (i, (reuse, fresh)) in plan.iter().zip(new_chunk_ids).enumerate() {
        let i = i as u64;
        match (reuse, fresh) {
            (Some(b), None) if *b == i => {
                if chunk_len_for_version(base.size, base.chunk_size, *b, 2)?
                    != chunk_len_for_version(new_size, new_chunk_size, i, 2)?
                {
                    return Err(Error::Invalid("delta reuse length"));
                }
                chunk_ids
                    .extend_from_slice(&base.chunk_id(*b).ok_or(Error::Invalid("delta entry"))?);
                chunk_key_slots.push(if base.chunk_key_slots.is_empty() {
                    0
                } else {
                    base.chunk_key_slots[*b as usize]
                });
            }
            (None, Some(id)) => {
                chunk_ids.extend_from_slice(id);
                chunk_key_slots.push(new_slot);
            }
            _ => return Err(Error::Invalid("delta entry")),
        }
    }
    let mut key_slots = base.key_slots.clone();
    key_slots.push(fresh_key.as_bytes().to_vec());
    let file = FileInfo {
        size: new_size,
        content_hash: content_hash.to_vec(),
        file_key: base.file_key.clone(),
        chunk_size: new_chunk_size,
        chunk_ids,
        thumb: None,
        media: None,
        format_version: 2,
        key_slots,
        chunk_key_slots,
        chunk_lengths: Vec::new(),
    };
    crate::index::validate_file(&file).map_err(Error::InvalidOp)?;
    Ok(file)
}

/// New content written with `format_version == 3` variable-sized FastCDC chunks.
#[derive(Clone, Copy, PartialEq)]
pub struct CdcDeltaTarget<'a> {
    pub node_id: Id,
    pub size: u64,
    pub chunk_size: u32,
    pub content_hash: Hash,
    pub chunk_lengths: &'a [u32],
    pub fingerprints: &'a [Hash],
}

/// Validated shift-resistant reuse plan for a `format_version == 3` FastCDC overwrite.
pub struct CdcDeltaPlan<'a> {
    base: DeltaBase<'a>,
    target: CdcDeltaTarget<'a>,
    reuse: Vec<Option<u64>>,
}

impl CdcDeltaPlan<'_> {
    /// `Some(base_index)` reuses chunk `base_index` from `base` (at any shifted position!).
    pub fn reuse(&self) -> &[Option<u64>] {
        &self.reuse
    }
}

/// Shift-resistant delta planner for `format_version == 3` FastCDC targets over any authenticated
/// `v2` or `v3` same-node base entry. Because `CHUNK_V2_VERSION` (`0x02`) binds `(vault_id, flags,
/// plain_len)` in its AEAD AAD and deliberately omits `(chunk_index, file_size)`, an unchanged
/// chunk from any base index `b` can be safely reused at any shifted target index `i` whenever
/// `(fingerprint, plain_len)` matches and `base.chunk_size <= target.chunk_size`.
pub fn plan_delta_cdc<'a>(
    delta_enabled: bool,
    target: CdcDeltaTarget<'a>,
    base: Option<DeltaBase<'a>>,
    cached: (FingerprintKey, &[Hash]),
) -> std::result::Result<CdcDeltaPlan<'a>, RekeyReason> {
    let (cached_key, base_fingerprints) = cached;
    if !delta_enabled {
        return Err(RekeyReason::DeltaDisabled);
    }
    let base = base
        .filter(|b| b.key.node_id == target.node_id)
        .ok_or(RekeyReason::NoSameNodeBase)?;
    let file = base.file;
    if !file.uses_v2_envelope()
        || crate::index::validate_file(file).is_err()
        || file.file_key().is_none()
    {
        return Err(RekeyReason::BaseNotV2);
    }
    let base_count = file.chunk_count().map_err(|_| RekeyReason::BaseNotV2)?;
    if target.size < MIN_DELTA_FILE_SIZE {
        return Err(RekeyReason::TooSmall);
    }
    if file.key_slots.len() >= FileInfo::MAX_KEY_SLOTS {
        return Err(RekeyReason::SlotsFull);
    }
    if cached_key != base.key || base_fingerprints.len() as u64 != base_count {
        return Err(RekeyReason::StaleFingerprints);
    }
    if crate::blob::check_chunk_size_for_version(target.chunk_size, 3).is_err()
        || target.chunk_lengths.is_empty()
        || target.chunk_lengths.len() != target.fingerprints.len()
        || target.chunk_lengths.len() > crate::blob::MAX_FILE_CHUNKS_V2
    {
        return Err(RekeyReason::NewLayout);
    }
    let mut total = 0u64;
    for &len in target.chunk_lengths {
        if !(1..=target.chunk_size).contains(&len) {
            return Err(RekeyReason::NewLayout);
        }
        total = total
            .checked_add(u64::from(len))
            .ok_or(RekeyReason::NewLayout)?;
    }
    if total != target.size {
        return Err(RekeyReason::NewLayout);
    }

    let mut base_lookup =
        std::collections::HashMap::<(Hash, u32), u64>::with_capacity(base_fingerprints.len());
    if file.chunk_size <= target.chunk_size {
        for (b_idx, &fp) in base_fingerprints.iter().enumerate() {
            let b = b_idx as u64;
            if let Ok(blen) = file.chunk_len(b) {
                base_lookup.entry((fp, blen as u32)).or_insert(b);
            }
        }
    }

    let plan: Vec<Option<u64>> = target
        .fingerprints
        .iter()
        .zip(target.chunk_lengths)
        .map(|(&fp, &clen)| base_lookup.get(&(fp, clen)).copied())
        .collect();
    let changed = plan.iter().filter(|p| p.is_none()).count();
    if FileInfo::should_rekey_compact(file.key_slots.len(), changed, plan.len()) {
        return Err(RekeyReason::TooManyChanged);
    }
    Ok(CdcDeltaPlan {
        base,
        target,
        reuse: plan,
    })
}

/// Builds a `format_version == 3` delta `FileInfo` from a shift-resistant `CdcDeltaPlan`.
pub fn build_delta_entry_cdc(
    base: DeltaBase<'_>,
    target: CdcDeltaTarget<'_>,
    plan: &CdcDeltaPlan<'_>,
    new_chunk_ids: &[Option<Hash>],
    fresh_key: &crate::FileKey,
) -> Result<FileInfo> {
    if base != plan.base || target != plan.target {
        return Err(Error::Invalid("delta plan mismatch"));
    }
    let base = base.file;
    let reuse_list = plan.reuse();
    if new_chunk_ids.len() != reuse_list.len() || target.chunk_lengths.len() != reuse_list.len() {
        return Err(Error::Invalid("delta entry"));
    }
    let new_slot =
        u8::try_from(base.key_slots.len() + 1).map_err(|_| Error::Invalid("delta entry"))?;
    let mut chunk_ids = Vec::with_capacity(reuse_list.len() * 32);
    let mut chunk_key_slots = Vec::with_capacity(reuse_list.len());
    for (i, (reuse, fresh)) in reuse_list.iter().zip(new_chunk_ids).enumerate() {
        match (reuse, fresh) {
            (Some(b), None) => {
                if base.chunk_len(*b)? != target.chunk_lengths[i] as usize {
                    return Err(Error::Invalid("delta reuse length"));
                }
                chunk_ids
                    .extend_from_slice(&base.chunk_id(*b).ok_or(Error::Invalid("delta entry"))?);
                chunk_key_slots.push(if base.chunk_key_slots.is_empty() {
                    0
                } else {
                    *base
                        .chunk_key_slots
                        .get(*b as usize)
                        .ok_or(Error::Invalid("delta entry"))?
                });
            }
            (None, Some(id)) => {
                chunk_ids.extend_from_slice(id);
                chunk_key_slots.push(new_slot);
            }
            _ => return Err(Error::Invalid("delta entry")),
        }
    }
    let mut key_slots = base.key_slots.clone();
    key_slots.push(fresh_key.as_bytes().to_vec());
    let file = FileInfo {
        size: target.size,
        content_hash: target.content_hash.to_vec(),
        file_key: base.file_key.clone(),
        chunk_size: target.chunk_size,
        chunk_ids,
        thumb: None,
        media: None,
        format_version: 3,
        key_slots,
        chunk_key_slots,
        chunk_lengths: target.chunk_lengths.to_vec(),
    };
    crate::index::validate_file(&file).map_err(Error::InvalidOp)?;
    Ok(file)
}
