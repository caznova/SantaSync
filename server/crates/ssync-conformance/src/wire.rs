use anyhow::{Context, Result, ensure};
use std::ops::Range;

pub fn random_bytes(len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    rand::fill(bytes.as_mut_slice());
    bytes
}

pub fn record_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

pub fn blob_id(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub enum ByteRange {
    Closed(usize, usize),
    From(usize),
    Suffix(usize),
}

impl ByteRange {
    pub fn header(&self) -> String {
        match self {
            Self::Closed(a, b) => format!("bytes={a}-{b}"),
            Self::From(a) => format!("bytes={a}-"),
            Self::Suffix(n) => format!("bytes=-{n}"),
        }
    }

    pub fn slice(&self, len: usize) -> Option<Range<usize>> {
        let range = match *self {
            Self::Closed(a, b) => a..b.saturating_add(1).min(len),
            Self::From(a) => a..len,
            Self::Suffix(n) => len.saturating_sub(n)..len,
        };
        (!range.is_empty()).then_some(range)
    }
}

#[derive(Debug, PartialEq)]
pub struct Frame<'a> {
    pub seq: u64,
    pub id: [u8; 16],
    pub payload: &'a [u8],
}

pub fn frames(mut bytes: &[u8]) -> Result<Vec<Frame<'_>>> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let header = bytes
            .get(..28)
            .with_context(|| format!("expected 28-byte frame header, got {} bytes", bytes.len()))?;
        let seq = u64::from_be_bytes(header[..8].try_into()?);
        let len = u32::from_be_bytes(header[8..12].try_into()?) as usize;
        ensure!(
            (1..=8_388_608).contains(&len),
            "expected frame length 1..=8388608, got {len} at seq {seq}"
        );
        let rest = &bytes[28..];
        let payload = rest.get(..len).with_context(|| {
            format!(
                "expected frame {seq} payload of {len} bytes, got {}",
                rest.len()
            )
        })?;
        out.push(Frame {
            seq,
            id: header[12..].try_into()?,
            payload,
        });
        bytes = &rest[len..];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_use_wire_lengths_alphabet_and_randomness() {
        let ids = (0..128)
            .map(|_| record_id())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(ids.len(), 128);
        for id in ids {
            assert_eq!(id.len(), 32);
            assert_eq!(hex::encode(hex::decode(&id).unwrap()), id);
        }
        assert_eq!(
            blob_id(b"abc"),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
    }

    #[test]
    fn inclusive_ranges_and_clipping() {
        use ByteRange::*;
        assert_eq!(Closed(1, 1).slice(3), Some(1..2));
        assert_eq!(Closed(1, usize::MAX).slice(3), Some(1..3));
        assert_eq!(Suffix(9).slice(3), Some(0..3));
        assert_eq!(Suffix(1).slice(3), Some(2..3));
        assert_eq!(From(2).slice(3), Some(2..3));
        assert_eq!(Closed(2, 1).slice(3), None);
        assert_eq!(Suffix(0).slice(3), None);
        assert_eq!(From(3).slice(3), None);
    }

    fn sample() -> Vec<u8> {
        let mut bytes = vec![1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 3];
        bytes.extend(0..16);
        bytes.extend([255, 0, 127]);
        bytes
    }

    #[test]
    fn frames_decode_big_endian_without_padding() {
        let bytes = [sample(), sample()].concat();
        let parsed = frames(&bytes).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], parsed[1]);
        assert_eq!(parsed[0].seq, 0x0102030405060708);
        assert_eq!(parsed[0].id, std::array::from_fn(|i| i as u8));
        assert_eq!(parsed[0].payload, [255, 0, 127]);
        assert!(frames(&[]).unwrap().is_empty());
    }

    #[test]
    fn rejects_truncation_padding_and_illegal_lengths() {
        let mut bytes = sample();
        for end in 1..bytes.len() {
            assert!(frames(&bytes[..end]).is_err());
        }
        bytes.push(0);
        assert!(frames(&bytes).is_err());
        for len in [0u32, 8_388_609, u32::MAX] {
            bytes[8..12].copy_from_slice(&len.to_be_bytes());
            assert!(frames(&bytes).is_err());
        }
    }
}
