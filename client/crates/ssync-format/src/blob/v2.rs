use super::{check_chunk_size_for_version, chunk_len_for_version, open_chunk};
use crate::{Error, FileKey, Id, Result, crypto, crypto::FreshNonce};
#[cfg(test)]
mod tests;

use std::io::Read;
use zeroize::Zeroizing;

pub const CHUNK_V1_VERSION: u8 = 1;
pub const CHUNK_V2_VERSION: u8 = 2;
pub const CHUNK_V2_FLAG_ZSTD: u8 = 1;
pub const CHUNK_V2_HEADER_LEN: usize = 1 + 1 + 4 + 24;
pub const CHUNK_V2_OVERHEAD: usize = CHUNK_V2_HEADER_LEN + 16;
const CHUNK_V2_AAD_PREFIX: &[u8] = b"sSync v2 chunk";
const ZSTD_MAGIC: &[u8] = b"\x28\xb5\x2f\xfd";

pub fn is_likely_compressible(name: Option<&str>, mime: Option<&str>, sample: &[u8]) -> bool {
    const SKIP: &str = "jpg jpeg heic heif png webp gif avif jxl mp4 mov m4v mkv webm avi mp3 aac m4a ogg opus flac zip 7z rar gz tgz bz2 xz zst zstd lz4 br dmg apk ipa woff2 pdf";
    if name
        .and_then(|s| s.rsplit_once('.'))
        .is_some_and(|(_, ext)| {
            SKIP.split_ascii_whitespace()
                .any(|e| e.eq_ignore_ascii_case(ext))
        })
    {
        return false;
    }
    let mime = mime
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime.starts_with("video/")
        || matches!(
            mime.as_str(),
            "image/jpeg"
                | "image/png"
                | "image/heic"
                | "image/webp"
                | "image/gif"
                | "audio/mpeg"
                | "application/zip"
                | "application/gzip"
                | "application/zstd"
                | "application/pdf"
        )
    {
        return false;
    }
    if [
        b"\xff\xd8\xff".as_slice(),
        b"\x89PNG",
        b"GIF87a",
        b"GIF89a",
        b"PK\x03\x04",
        b"\x1f\x8b",
        ZSTD_MAGIC,
        b"\x1a\x45\xdf\xa3",
    ]
    .iter()
    .any(|m| sample.starts_with(m))
        || sample.get(4..8) == Some(b"ftyp")
        || (sample.starts_with(b"RIFF") && sample.get(8..12) == Some(b"WEBP"))
    {
        return false;
    }
    let probe = &sample[..sample.len().min(4096)];
    if probe.len() < 256 {
        return true;
    }
    let mut freq = [0u16; 256];
    for &b in probe {
        freq[usize::from(b)] += 1;
    }
    let entropy: f64 = freq
        .into_iter()
        .filter(|&n| n != 0)
        .map(|n| {
            let p = f64::from(n) / probe.len() as f64;
            -p * p.log2()
        })
        .sum();
    entropy < 7.5
}

fn aad(vault: &Id, flags: u8, len: u32) -> [u8; 35] {
    let mut aad = [0; 35];
    aad[..14].copy_from_slice(CHUNK_V2_AAD_PREFIX);
    aad[14..30].copy_from_slice(vault);
    aad[30] = flags;
    aad[31..].copy_from_slice(&len.to_be_bytes());
    aad
}

pub fn seal_chunk_v2(
    key: &FileKey,
    vault_id: &Id,
    chunk_size: u32,
    plain: &[u8],
    try_compress: bool,
) -> Result<Vec<u8>> {
    seal_chunk_v2_with(
        key,
        vault_id,
        chunk_size,
        plain,
        try_compress,
        FreshNonce::new()?,
    )
}
pub(crate) fn seal_chunk_v2_with(
    key: &FileKey,
    vault_id: &Id,
    chunk_size: u32,
    plain: &[u8],
    try_compress: bool,
    nonce: FreshNonce,
) -> Result<Vec<u8>> {
    check_chunk_size_for_version(chunk_size, 2)?;
    if !(1..=chunk_size as usize).contains(&plain.len()) {
        return Err(Error::Invalid("chunk v2 length"));
    }
    let compressed;
    let (flags, payload) = if try_compress {
        compressed = Zeroizing::new(
            zstd::bulk::compress(plain, 3).map_err(|_| Error::Invalid("zstd compression"))?,
        );
        if compressed.len() * 10 < plain.len() * 9 {
            (CHUNK_V2_FLAG_ZSTD, compressed.as_slice())
        } else {
            (0, plain)
        }
    } else {
        (0, plain)
    };
    let aad = aad(vault_id, flags, plain.len() as u32);
    let mut prefix = [CHUNK_V2_VERSION; 6];
    prefix[1..].copy_from_slice(&aad[30..]);
    crypto::seal_prefixed(key.as_bytes(), nonce, &aad, payload, &prefix)
}

fn decompress(payload: &[u8], expected: usize, chunk_size: u32) -> Result<Vec<u8>> {
    let err = |_| Error::Invalid("chunk v2 zstd");
    if !payload.starts_with(ZSTD_MAGIC) || payload.len() < 6 {
        return Err(Error::Invalid("chunk v2 zstd"));
    }
    // Single-segment frames use content size as their window. Other frames encode
    // a separate window descriptor (RFC 8878 section 3.1.1.1.2).
    if zstd::zstd_safe::get_frame_content_size(payload)
        .map_err(|_| Error::Invalid("chunk v2 zstd"))?
        .is_some_and(|len| len != expected as u64)
    {
        return Err(Error::Invalid("chunk v2 length"));
    }
    if payload[4] & 0x20 == 0 {
        let base = 1u64 << (10 + (payload[5] >> 3));
        if base + (base / 8) * u64::from(payload[5] & 7) > u64::from(chunk_size) {
            return Err(Error::Invalid("chunk v2 window"));
        }
    }
    let mut decoder = zstd::stream::read::Decoder::with_buffer(payload)
        .map_err(err)?
        .single_frame();
    decoder
        .window_log_max(chunk_size.next_power_of_two().ilog2())
        .map_err(err)?;
    let mut reader = (&mut decoder).take(expected as u64 + 1);
    let mut block = Zeroizing::new([0; 8192]);
    let mut output = Zeroizing::new(Vec::new());
    loop {
        let n = reader.read(&mut block[..]).map_err(err)?;
        if n == 0 {
            break;
        }
        let needed = output.len() + n;
        if needed > expected {
            return Err(Error::Invalid("chunk v2 zstd"));
        }
        if needed > output.capacity() {
            // Grow only for bytes actually produced; wipe the old plaintext allocation.
            let cap = needed.max(output.capacity() * 2).min(expected);
            let mut next = Zeroizing::new(Vec::with_capacity(cap));
            next.extend_from_slice(&output);
            output = next;
        }
        output.extend_from_slice(&block[..n]);
    }
    if output.len() != expected || !decoder.finish().is_empty() {
        return Err(Error::Invalid("chunk v2 zstd"));
    }
    Ok(std::mem::take(&mut *output))
}

pub fn open_chunk_v2(
    key: &FileKey,
    vault_id: &Id,
    expected_plain_len: usize,
    chunk_size: u32,
    blob: &[u8],
) -> Result<Vec<u8>> {
    check_chunk_size_for_version(chunk_size, 2)?;
    let expected = expected_plain_len;
    if !(1..=chunk_size as usize).contains(&expected)
        || blob.len() < CHUNK_V2_OVERHEAD
        || blob[0] != CHUNK_V2_VERSION
    {
        return Err(Error::Invalid("chunk v2 envelope"));
    }
    let flags = blob[1];
    if flags & !CHUNK_V2_FLAG_ZSTD != 0 {
        return Err(Error::Invalid("chunk v2 flags"));
    }
    let len = u32::from_be_bytes(blob[2..6].try_into().unwrap());
    let ct_len = blob.len() - CHUNK_V2_OVERHEAD;
    if len as usize != expected
        || !(1..=expected).contains(&ct_len)
        || (flags == 0 && ct_len != expected)
    {
        return Err(Error::Invalid("chunk v2 length"));
    }
    let mut payload = Zeroizing::new(crypto::decrypt(
        key.as_bytes(),
        blob[6..30].try_into().unwrap(),
        &aad(vault_id, flags, len),
        &blob[30..],
    )?);
    if flags == 0 {
        if payload.len() != expected {
            return Err(Error::Invalid("chunk v2 length"));
        }
        Ok(std::mem::take(&mut *payload))
    } else {
        decompress(&payload, expected, chunk_size)
    }
}

/// Opens a chunk using the authenticated `FileInfo` format version, not the blob's version alone.
/// The caller must verify the blob id first and supply the selected chunk key.
pub fn open_chunk_for_version(
    key: &FileKey,
    vault_id: &Id,
    format_version: u32,
    index: u64,
    file_size: u64,
    chunk_size: u32,
    blob: &[u8],
) -> Result<Vec<u8>> {
    match format_version {
        0 | 1 if blob.first() == Some(&CHUNK_V1_VERSION) => {
            open_chunk(key, index, file_size, chunk_size, blob)
        }
        2 if blob.first() == Some(&CHUNK_V2_VERSION) => open_chunk_v2(
            key,
            vault_id,
            chunk_len_for_version(file_size, chunk_size, index, format_version)?,
            chunk_size,
            blob,
        ),
        0..=2 => Err(Error::Invalid("chunk format version")),
        _ => Err(Error::Invalid("format version")),
    }
}

/// Dispatches by the blob tag alone. For a manifest-backed read, use `open_chunk_for_version`.
pub fn open_chunk_any(
    key: &FileKey,
    vault_id: &Id,
    index: u64,
    file_size: u64,
    chunk_size: u32,
    blob: &[u8],
) -> Result<Vec<u8>> {
    match blob.first() {
        Some(&CHUNK_V1_VERSION) => {
            open_chunk_for_version(key, vault_id, 1, index, file_size, chunk_size, blob)
        }
        Some(&CHUNK_V2_VERSION) => {
            open_chunk_for_version(key, vault_id, 2, index, file_size, chunk_size, blob)
        }
        _ => Err(Error::Invalid("chunk version")),
    }
}
