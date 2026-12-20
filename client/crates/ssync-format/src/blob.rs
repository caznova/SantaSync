//! Chunk and thumbnail blobs (FORMAT.md §4) and the byte-range helpers.

use std::ops::Range;

use crate::{Error, FileKey, Hash, Result, crypto, crypto::FreshNonce};

/// Chunk size writers use (4 MiB).
pub const WRITER_CHUNK_SIZE: u32 = 4_194_304;
/// V1 chunk-id cap, retained for v1 writers (FORMAT.md §4.1).
pub const MAX_FILE_CHUNKS: usize = 128_000;
/// Largest v1 file (500 GiB at the v1 writer chunk size).
pub const MAX_FILE_SIZE: u64 = MAX_FILE_CHUNKS as u64 * WRITER_CHUNK_SIZE as u64;
/// V2 chunk-id cap (2^17), independent of the legacy v1 cap.
pub const MAX_FILE_CHUNKS_V2: usize = 131_072;
/// Smallest chunk size readers accept.
pub const MIN_CHUNK_SIZE: u32 = 65_536;
/// Maximum chunk size accepted by v1 entries/readers.
pub const MAX_CHUNK_SIZE_V1: u32 = 8_388_608;
/// Maximum chunk size accepted by v2 entries/readers.
pub const MAX_CHUNK_SIZE_V2: u32 = 16_777_216;
/// The v1 reader bound used by the unversioned helpers (`check_chunk_size`, `chunk_count`,
/// `chunk_len`, `chunk_byte_range`, `chunks_for_range`). Unchanged from v1; use
/// `MAX_CHUNK_SIZE_V2` and the `*_for_version` helpers for v2 entries.
pub const MAX_CHUNK_SIZE: u32 = MAX_CHUNK_SIZE_V1;
pub const WRITER_CHUNK_SIZE_8M: u32 = MAX_CHUNK_SIZE_V1;
pub const WRITER_CHUNK_SIZE_16M: u32 = MAX_CHUNK_SIZE_V2;
pub const MAX_FILE_SIZE_V2_1T: u64 = MAX_FILE_CHUNKS_V2 as u64 * WRITER_CHUNK_SIZE_8M as u64;
pub const MAX_FILE_SIZE_V2_2T: u64 = MAX_FILE_CHUNKS_V2 as u64 * WRITER_CHUNK_SIZE_16M as u64;
const LEGACY_MAX_BLOB_BYTES: u64 = 16_777_216;

/// Select the default v2 chunk size or refuse a file outside the negotiated tiers.
pub fn adaptive_chunk_size(file_size: u64, blob_16m_framed: bool) -> Result<u32> {
    if file_size < 256 << 20 {
        Ok(WRITER_CHUNK_SIZE)
    } else if file_size <= MAX_FILE_SIZE_V2_1T {
        Ok(WRITER_CHUNK_SIZE_8M)
    } else if blob_16m_framed && file_size <= MAX_FILE_SIZE_V2_2T {
        Ok(WRITER_CHUNK_SIZE_16M)
    } else {
        Err(Error::FileTooLarge)
    }
}

/// Check a v2 writer's chosen chunk size before collecting ids or uploading.
/// Use the raw frame size: compression cannot be assumed to make a chunk fit.
pub fn writer_chunk_count_v2(size: u64, chunk_size: u32, blob_16m_framed: bool) -> Result<u64> {
    let count = chunk_count_for_version(size, chunk_size, 2)?;
    adaptive_chunk_size(size, blob_16m_framed)?;
    if count > MAX_FILE_CHUNKS_V2 as u64
        || (!blob_16m_framed
            && size.min(u64::from(chunk_size)) + CHUNK_V2_OVERHEAD as u64 > LEGACY_MAX_BLOB_BYTES)
    {
        return Err(Error::FileTooLarge);
    }
    Ok(count)
}

/// Check a v3 FastCDC writer's manifest bounds before sealing a record.
pub fn writer_check_v3(
    size: u64,
    chunk_size: u32,
    chunk_lengths: &[u32],
    blob_16m_framed: bool,
) -> Result<u64> {
    check_chunk_size_for_version(chunk_size, 3)?;
    adaptive_chunk_size(size, blob_16m_framed)?;
    if chunk_lengths.len() > MAX_FILE_CHUNKS_V2 {
        return Err(Error::FileTooLarge);
    }
    if (size == 0) != chunk_lengths.is_empty() {
        return Err(Error::Invalid("chunk lengths"));
    }
    let mut sum = 0u64;
    for &len in chunk_lengths {
        if !(1..=chunk_size).contains(&len) {
            return Err(Error::Invalid("chunk length"));
        }
        if !blob_16m_framed
            && u64::from(len) + CHUNK_V2_OVERHEAD as u64 > LEGACY_MAX_BLOB_BYTES
        {
            return Err(Error::FileTooLarge);
        }
        sum = sum
            .checked_add(u64::from(len))
            .ok_or(Error::FileTooLarge)?;
    }
    if sum != size {
        return Err(Error::Invalid("chunk lengths"));
    }
    Ok(chunk_lengths.len() as u64)
}

mod v2;
pub use v2::*;
/// Largest thumbnail plaintext (1 MiB).
pub const MAX_THUMB_BYTES: usize = 1_048_576;
/// Bytes a sealed v1 blob or record adds to its plaintext: version byte, nonce and tag.
pub const ENVELOPE_OVERHEAD: usize = crypto::OVERHEAD;

/// Largest stored size of chunk `index` of an entry of `format_version`: exactly
/// `41 + chunk_len` for v1, at most `46 + chunk_len` for v2 (compression only shrinks it).
/// Use this, not `ENVELOPE_OVERHEAD`, when reserving space for a chunk of any version.
pub fn max_chunk_blob_len_for_version(
    size: u64,
    chunk_size: u32,
    index: u64,
    format_version: u32,
) -> Result<u64> {
    let len = chunk_len_for_version(size, chunk_size, index, format_version)? as u64;
    let overhead = if matches!(format_version, 2 | 3) {
        CHUNK_V2_OVERHEAD
    } else {
        ENVELOPE_OVERHEAD
    };
    Ok(len + overhead as u64)
}

const CHUNK_AAD: &[u8] = b"sSync v1 chunk";
const THUMB_AAD: &[u8] = b"sSync v1 thumb";

/// Blob id: BLAKE3-256 of the stored bytes.
pub fn blob_id(stored: &[u8]) -> Hash {
    *blake3::hash(stored).as_bytes()
}

/// Checks that downloaded bytes hash to the requested id.
pub fn verify_blob_id(stored: &[u8], expected: &Hash) -> Result<()> {
    if blake3::hash(stored) == blake3::Hash::from_bytes(*expected) {
        Ok(())
    } else {
        Err(Error::HashMismatch)
    }
}

/// BLAKE3-256 of a whole plaintext (`FileInfo.content_hash`). For streaming use `blake3::Hasher`.
pub fn content_hash(plaintext: &[u8]) -> Hash {
    *blake3::hash(plaintext).as_bytes()
}

/// Checks the BLAKE3 of a whole plaintext against `content_hash` (constant time comparison).
pub fn verify_content_hash(actual: &Hash, expected: &Hash) -> Result<()> {
    if blake3::Hash::from_bytes(*actual) == blake3::Hash::from_bytes(*expected) {
        Ok(())
    } else {
        Err(Error::HashMismatch)
    }
}

/// `Ok` when `chunk_size` is within the v1 reader range (`65536..=8388608`).
/// For a manifest of any version use `check_chunk_size_for_version`.
pub fn check_chunk_size(chunk_size: u32) -> Result<()> {
    check_chunk_size_for_version(chunk_size, 1)
}

/// `Ok` when `chunk_size` is within the reader range of `format_version` (FORMAT.md §4.1):
/// `65536..=8388608` for 0 and 1, `65536..=16777216` for 2. Other versions are refused.
pub fn check_chunk_size_for_version(chunk_size: u32, format_version: u32) -> Result<()> {
    let max = if format_version < 2 {
        MAX_CHUNK_SIZE_V1
    } else if matches!(format_version, 2 | 3) {
        MAX_CHUNK_SIZE_V2
    } else {
        return Err(Error::Invalid("format version"));
    };
    if (MIN_CHUNK_SIZE..=max).contains(&chunk_size) {
        Ok(())
    } else {
        Err(Error::Invalid("chunk size"))
    }
}

/// Number of chunks of a v1 file: `ceil(size / chunk_size)`; zero for an empty file.
/// V1 chunk-size bounds; see `chunk_count_for_version`.
pub fn chunk_count(size: u64, chunk_size: u32) -> Result<u64> {
    chunk_count_for_version(size, chunk_size, 1)
}

/// `chunk_count` with the chunk-size bounds of `format_version`.
pub fn chunk_count_for_version(size: u64, chunk_size: u32, format_version: u32) -> Result<u64> {
    check_chunk_size_for_version(chunk_size, format_version)?;
    Ok(size.div_ceil(u64::from(chunk_size)))
}

/// Preflight a file entry before collecting ids or uploading blobs. Unlike `chunk_count`
/// (also used by readers), this enforces the v1 writer's file and chunk-list limits.
pub fn writer_chunk_count(size: u64, chunk_size: u32) -> Result<u64> {
    let count = chunk_count_for_version(size, chunk_size, 1)?;
    if size > MAX_FILE_SIZE || count > MAX_FILE_CHUNKS as u64 {
        return Err(Error::FileTooLarge);
    }
    Ok(count)
}

/// Expected plaintext length of chunk `index` of a v1 file. Errors when the index is past the
/// last chunk. V1 chunk-size bounds; see `chunk_len_for_version`.
pub fn chunk_len(size: u64, chunk_size: u32, index: u64) -> Result<usize> {
    chunk_len_for_version(size, chunk_size, index, 1)
}

/// `chunk_len` with the chunk-size bounds of `format_version`.
pub fn chunk_len_for_version(
    size: u64,
    chunk_size: u32,
    index: u64,
    format_version: u32,
) -> Result<usize> {
    let count = chunk_count_for_version(size, chunk_size, format_version)?;
    if index >= count {
        return Err(Error::Invalid("chunk index"));
    }
    let start = index * u64::from(chunk_size);
    let len = (size - start).min(u64::from(chunk_size));
    usize::try_from(len).map_err(|_| Error::Invalid("chunk index"))
}

/// Plaintext byte range `[start, end)` held by chunk `index` of a v1 file.
pub fn chunk_byte_range(size: u64, chunk_size: u32, index: u64) -> Result<Range<u64>> {
    chunk_byte_range_for_version(size, chunk_size, index, 1)
}

/// `chunk_byte_range` with the chunk-size bounds of `format_version`.
pub fn chunk_byte_range_for_version(
    size: u64,
    chunk_size: u32,
    index: u64,
    format_version: u32,
) -> Result<Range<u64>> {
    let len = chunk_len_for_version(size, chunk_size, index, format_version)? as u64;
    let start = index * u64::from(chunk_size);
    Ok(start..start + len)
}

/// Chunk indexes covering plaintext bytes `[offset, offset + len)` of a v1 file.
///
/// The range is clamped to the file size; an empty result means nothing to read
/// (`len == 0`, an empty file, or `offset >= size`).
pub fn chunks_for_range(size: u64, chunk_size: u32, offset: u64, len: u64) -> Result<Range<u64>> {
    chunks_for_range_for_version(size, chunk_size, offset, len, 1)
}

/// `chunks_for_range` with the chunk-size bounds of `format_version`.
pub fn chunks_for_range_for_version(
    size: u64,
    chunk_size: u32,
    offset: u64,
    len: u64,
    format_version: u32,
) -> Result<Range<u64>> {
    check_chunk_size_for_version(chunk_size, format_version)?;
    let end = offset.saturating_add(len).min(size);
    if offset >= end {
        return Ok(0..0);
    }
    let cs = u64::from(chunk_size);
    Ok(offset / cs..end.div_ceil(cs))
}

fn chunk_aad(index: u64, file_size: u64) -> [u8; 30] {
    let mut aad = [0; 30];
    aad[..14].copy_from_slice(CHUNK_AAD);
    aad[14..22].copy_from_slice(&index.to_be_bytes());
    aad[22..].copy_from_slice(&file_size.to_be_bytes());
    aad
}

/// Encrypts chunk `index` of a file of `file_size` bytes. The plaintext length must be exactly the
/// expected length for that index (`chunk_len`).
pub fn seal_chunk(
    key: &FileKey,
    index: u64,
    file_size: u64,
    chunk_size: u32,
    plain: &[u8],
) -> Result<Vec<u8>> {
    seal_chunk_with(key, index, file_size, chunk_size, plain, FreshNonce::new()?)
}

pub(crate) fn seal_chunk_with(
    key: &FileKey,
    index: u64,
    file_size: u64,
    chunk_size: u32,
    plain: &[u8],
    nonce: FreshNonce,
) -> Result<Vec<u8>> {
    if plain.len() != chunk_len_for_version(file_size, chunk_size, index, 1)? {
        return Err(Error::Invalid("chunk length"));
    }
    crypto::seal_frame(key.as_bytes(), nonce, &chunk_aad(index, file_size), plain)
}

/// Authenticates and decrypts chunk `index`, then checks the plaintext length for that index.
/// Does not check the blob id; call `verify_blob_id` on the downloaded bytes first.
pub fn open_chunk(
    key: &FileKey,
    index: u64,
    file_size: u64,
    chunk_size: u32,
    blob: &[u8],
) -> Result<Vec<u8>> {
    let expected = chunk_len_for_version(file_size, chunk_size, index, 1)?;
    if blob.len() != ENVELOPE_OVERHEAD + expected {
        // Reject before decryption; a wrong-length blob cannot be the chunk we asked for.
        return Err(Error::Invalid("chunk blob length"));
    }
    let plain = crypto::open_frame(key.as_bytes(), &chunk_aad(index, file_size), blob)?;
    if plain.len() != expected {
        return Err(Error::Invalid("chunk length"));
    }
    Ok(plain)
}

/// Opens chunk `index` of an authenticated file entry of any format version (FORMAT.md §4.1, §5.4,
/// §6). Verifies the blob id against `file.chunk_id(index)`, selects the chunk key from
/// `file_key`/`key_slots`/`chunk_key_slots`, and dispatches on `file.format_version` (a blob
/// whose tag does not match the entry's version is refused). Readers of v1 and v2 entries should
/// call this instead of `open_chunk` with `file.file_key()`.
pub fn open_file_chunk(
    file: &crate::record::FileInfo,
    vault_id: &crate::Id,
    index: u64,
    blob: &[u8],
) -> Result<Vec<u8>> {
    let id = file.chunk_id(index).ok_or(Error::Invalid("chunk index"))?;
    verify_blob_id(blob, &id)?;
    let key = file
        .key_for_chunk(index)
        .ok_or(Error::Invalid("chunk key slot"))?;
    if file.format_version == 3 {
        if blob.first() != Some(&CHUNK_V2_VERSION) {
            return Err(Error::Invalid("chunk format version"));
        }
        return open_chunk_v2(
            &key,
            vault_id,
            file.chunk_len(index)?,
            file.chunk_size,
            blob,
        );
    }
    open_chunk_for_version(
        &key,
        vault_id,
        file.format_version,
        index,
        file.size,
        file.chunk_size,
        blob,
    )
}

/// Encrypts a thumbnail JPEG (at most `MAX_THUMB_BYTES`).
pub fn seal_thumb(key: &FileKey, jpeg: &[u8]) -> Result<Vec<u8>> {
    seal_thumb_with(key, jpeg, FreshNonce::new()?)
}

pub(crate) fn seal_thumb_with(key: &FileKey, jpeg: &[u8], nonce: FreshNonce) -> Result<Vec<u8>> {
    if jpeg.is_empty() || jpeg.len() > MAX_THUMB_BYTES {
        return Err(Error::Invalid("thumbnail length"));
    }
    crypto::seal_frame(key.as_bytes(), nonce, THUMB_AAD, jpeg)
}

/// Authenticates and decrypts a thumbnail blob.
pub fn open_thumb(key: &FileKey, blob: &[u8]) -> Result<Vec<u8>> {
    if !(ENVELOPE_OVERHEAD + 1..=ENVELOPE_OVERHEAD + MAX_THUMB_BYTES).contains(&blob.len()) {
        return Err(Error::Invalid("thumbnail length"));
    }
    crypto::open_frame(key.as_bytes(), THUMB_AAD, blob)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_reader_checks_both_length_limits() {
        let key = FileKey::from_bytes(&[7; 32]);
        for n in [0, 1, MAX_THUMB_BYTES, MAX_THUMB_BYTES + 1] {
            let plain = vec![0; n];
            let frame = crypto::seal_frame(
                key.as_bytes(),
                FreshNonce::new().unwrap(),
                THUMB_AAD,
                &plain,
            )
            .unwrap();
            let opened = open_thumb(&key, &frame);
            if (1..=MAX_THUMB_BYTES).contains(&n) {
                assert_eq!(opened.unwrap(), plain);
            } else {
                assert_eq!(opened, Err(Error::Invalid("thumbnail length")));
            }
        }
    }

    #[test]
    fn aad_layout() {
        let aad = chunk_aad(1, 0x0102);
        assert_eq!(&aad[..14], b"sSync v1 chunk");
        assert_eq!(&aad[14..22], &[0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(&aad[22..], &[0, 0, 0, 0, 0, 0, 1, 2]);
    }
}
