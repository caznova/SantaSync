//! Deterministic Normalized Gear-Hash Content-Defined Chunking (FastCDC) for `FileInfo` v3.
//!
//! Cutpoints depend only on a 64-byte rolling content window and fixed tier bounds
//! `(min_size, avg_size, max_size)`, so byte insertions or deletions near the start of a file
//! shift at most one or two local chunk boundaries while leaving all subsequent chunk payloads
//! and BLAKE3 fingerprints identical.

use crate::{
    Error, Result,
    blob::{
        MAX_FILE_SIZE_V2_1T, MAX_FILE_SIZE_V2_2T, MIN_CHUNK_SIZE, WRITER_CHUNK_SIZE,
        WRITER_CHUNK_SIZE_8M, WRITER_CHUNK_SIZE_16M,
    },
};

const TIER_64G: u64 = 64 << 30;
const TIER_256G: u64 = 256 << 30;
const TIER_512G: u64 = 512 << 30;

/// Deterministic 256-entry Gear rolling-hash table generated from SplitMix64 (`"SSYNC_CD"`).
const GEAR: [u64; 256] = {
    let mut table = [0u64; 256];
    let mut state: u64 = 0x5353_594e_435f_4344;
    let mut i = 0;
    while i < 256 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        table[i] = z;
        i += 1;
    }
    table
};

/// FastCDC chunking bounds for a `format_version == 3` file entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CdcParams {
    pub min_size: u32,
    pub avg_size: u32,
    pub max_size: u32,
    mask_s: u64,
    mask_l: u64,
}

impl CdcParams {
    /// Construct validated FastCDC parameters from explicit `(min_size, avg_size, max_size)`.
    pub fn new(min_size: u32, avg_size: u32, max_size: u32) -> Result<Self> {
        if min_size < MIN_CHUNK_SIZE
            || avg_size < min_size
            || max_size < avg_size
            || max_size > WRITER_CHUNK_SIZE_16M
        {
            return Err(Error::Invalid("cdc chunk bounds"));
        }
        let bits = avg_size.next_power_of_two().ilog2().clamp(12, 26);
        let mask_s = !0u64 << (64 - (bits + 1));
        let mask_l = !0u64 << (64 - (bits - 1));
        Ok(Self {
            min_size,
            avg_size,
            max_size,
            mask_s,
            mask_l,
        })
    }

    /// Select tier-invariant FastCDC parameters for `file_size` and `max_chunk_size`.
    ///
    /// Within each size tier, `(min_size, avg_size, max_size)` is invariant with respect to
    /// exact `file_size`, and `ceil(file_size / min_size) <= MAX_FILE_CHUNKS_V2` (`131_072`)
    /// holds unconditionally.
    pub fn for_max_chunk(file_size: u64, max_chunk_size: u32, blob_16m_framed: bool) -> Result<Self> {
        if file_size > MAX_FILE_SIZE_V2_2T
            || (!blob_16m_framed && file_size > MAX_FILE_SIZE_V2_1T)
        {
            return Err(Error::FileTooLarge);
        }
        let (tier_min, tier_avg, tier_max) = if file_size <= TIER_64G {
            (512 * 1024, 1024 * 1024, WRITER_CHUNK_SIZE)
        } else if file_size <= TIER_256G {
            (2 * 1024 * 1024, 4 * 1024 * 1024, WRITER_CHUNK_SIZE_8M)
        } else if file_size <= TIER_512G {
            (4 * 1024 * 1024, 6 * 1024 * 1024, WRITER_CHUNK_SIZE_8M)
        } else if file_size <= MAX_FILE_SIZE_V2_1T {
            if blob_16m_framed && max_chunk_size >= WRITER_CHUNK_SIZE_16M {
                (8 * 1024 * 1024, 12 * 1024 * 1024, WRITER_CHUNK_SIZE_16M)
            } else {
                (WRITER_CHUNK_SIZE_8M, WRITER_CHUNK_SIZE_8M, WRITER_CHUNK_SIZE_8M)
            }
        } else {
            (WRITER_CHUNK_SIZE_16M, WRITER_CHUNK_SIZE_16M, WRITER_CHUNK_SIZE_16M)
        };
        let max_size = max_chunk_size.max(tier_min).min(if blob_16m_framed {
            WRITER_CHUNK_SIZE_16M
        } else {
            WRITER_CHUNK_SIZE_8M
        });
        let max_size = if max_chunk_size >= tier_min {
            max_size.min(max_chunk_size.max(tier_max))
        } else {
            return Err(Error::FileTooLarge);
        };
        let min_size = tier_min.min(max_size);
        let avg_size = tier_avg.clamp(min_size, max_size);
        Self::new(min_size, avg_size, max_size)
    }

    /// Select default FastCDC parameters for `file_size` and server `blob_16m_framed` support.
    pub fn for_file(file_size: u64, blob_16m_framed: bool) -> Result<Self> {
        let max_chunk = if file_size <= TIER_64G {
            WRITER_CHUNK_SIZE
        } else if file_size <= TIER_512G || (!blob_16m_framed && file_size <= MAX_FILE_SIZE_V2_1T) {
            WRITER_CHUNK_SIZE_8M
        } else if blob_16m_framed && file_size <= MAX_FILE_SIZE_V2_2T {
            WRITER_CHUNK_SIZE_16M
        } else {
            return Err(Error::FileTooLarge);
        };
        Self::for_max_chunk(file_size, max_chunk, blob_16m_framed)
    }

    /// Determine the next FastCDC chunk length from `buf`.
    ///
    /// Callers must pass at least `max_size` bytes when `!eof` (or the remaining tail when `eof`).
    /// Returns `0` only if `buf` is empty.
    pub fn cut_chunk(&self, buf: &[u8], eof: bool) -> usize {
        if buf.is_empty() {
            return 0;
        }
        let max_len = (self.max_size as usize).min(buf.len());
        let min_len = self.min_size as usize;
        if max_len <= min_len {
            debug_assert!(eof || max_len == self.max_size as usize);
            return max_len;
        }
        if self.min_size == self.max_size {
            return max_len;
        }
        let normal_len = (self.avg_size as usize).min(max_len);

        // Gear hash at index `i` depends strictly on the latest 64 bytes (`(x << 64) mod 2^64 == 0`),
        // so warming 64 bytes before `min_len` yields bit-identical cutpoints while skipping
        // `min_len - 64` bytes of rolling-hash work.
        let mut fp = 0u64;
        let warm_start = min_len.saturating_sub(64);
        for &b in &buf[warm_start..min_len] {
            fp = (fp << 1).wrapping_add(GEAR[usize::from(b)]);
        }

        for (offset, &b) in buf[min_len..normal_len].iter().enumerate() {
            fp = (fp << 1).wrapping_add(GEAR[usize::from(b)]);
            if fp & self.mask_s == 0 {
                return min_len + offset + 1;
            }
        }
        for (offset, &b) in buf[normal_len..max_len].iter().enumerate() {
            fp = (fp << 1).wrapping_add(GEAR[usize::from(b)]);
            if fp & self.mask_l == 0 {
                return normal_len + offset + 1;
            }
        }
        max_len
    }

    /// Partition an in-memory slice into FastCDC chunk lengths summing to `bytes.len()`.
    pub fn chunk_lengths(&self, bytes: &[u8]) -> Vec<u32> {
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < bytes.len() {
            let rem = &bytes[pos..];
            let eof = rem.len() <= self.max_size as usize;
            let window = &rem[..rem.len().min(self.max_size as usize)];
            let len = self.cut_chunk(window, eof);
            out.push(len as u32);
            pos += len;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fastcdc_reconverges_after_prefix_insertion() {
        // Use small valid bounds (min=64 KiB, avg=128 KiB, max=512 KiB) to test 4 MiB quickly.
        let params = CdcParams::new(64 * 1024, 128 * 1024, 512 * 1024).unwrap();
        let mut base = vec![0u8; 4 * 1024 * 1024];
        let mut xof = blake3::Hasher::new().update(b"cdc-test-seed").finalize_xof();
        xof.fill(&mut base);

        let base_lens = params.chunk_lengths(&base);
        assert!(base_lens.len() >= 12);
        assert_eq!(base_lens.iter().map(|&n| n as usize).sum::<usize>(), base.len());
        assert!(base_lens.iter().all(|&n| (64 * 1024..=512 * 1024).contains(&n) || n < 64 * 1024));

        let mut base_hashes = std::collections::HashSet::new();
        let mut offset = 0usize;
        for &len in &base_lens {
            let end = offset + len as usize;
            base_hashes.insert(*blake3::hash(&base[offset..end]).as_bytes());
            offset = end;
        }

        // Prepend 317 bytes at offset 0 — fixed chunking would miss 100% of chunks!
        let mut shifted = b"inserted-header-prefix-at-offset-zero-".repeat(9);
        shifted.truncate(317);
        shifted.extend_from_slice(&base);

        let shifted_lens = params.chunk_lengths(&shifted);
        assert_eq!(
            shifted_lens.iter().map(|&n| n as usize).sum::<usize>(),
            shifted.len()
        );

        let mut reused = 0usize;
        let mut pos = 0usize;
        for &len in &shifted_lens {
            let end = pos + len as usize;
            if base_hashes.contains(blake3::hash(&shifted[pos..end]).as_bytes()) {
                reused += 1;
            }
            pos = end;
        }
        // All chunks after the first 1-2 reconvergence chunks must match identically!
        assert!(
            reused + 2 >= base_lens.len(),
            "expected shift-resistant reconvergence: reused={reused} of base_chunks={}",
            base_lens.len()
        );
    }
}
