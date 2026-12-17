//! Deterministic synthetic opaque objects. Object `(stream, index)` has a
//! length in `[min, max]` and bytes drawn from a BLAKE3 XOF keyed by the seed,
//! so any run can regenerate and byte-check every object without storing it.
use std::ops::RangeInclusive;

pub const FRAME_HEADER: usize = 36;
/// Pack record framing in `docs/PACK_STORAGE.md`: magic+id+len and checksum.
pub const PACK_RECORD_OVERHEAD: u64 = 4 + 32 + 4 + 32;
pub const MICRO_BLOB: u64 = 64 * 1024;
pub const SEGMENT_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Fixture {
    seed: u64,
    sizes: RangeInclusive<u32>,
}

impl Fixture {
    pub fn new(seed: u64, sizes: RangeInclusive<u32>) -> Self {
        assert!(*sizes.start() >= 1 && sizes.start() <= sizes.end());
        Self { seed, sizes }
    }

    fn xof(&self, stream: u32, index: u64, purpose: &[u8]) -> blake3::OutputReader {
        let mut h = blake3::Hasher::new_derive_key("ssync storage q1 fixture v1");
        h.update(&self.seed.to_be_bytes());
        h.update(&stream.to_be_bytes());
        h.update(&index.to_be_bytes());
        h.update(purpose);
        h.finalize_xof()
    }

    pub fn len(&self, stream: u32, index: u64) -> u32 {
        let mut b = [0u8; 8];
        self.xof(stream, index, b"len").fill(&mut b);
        let span = u64::from(self.sizes.end() - self.sizes.start()) + 1;
        self.sizes.start() + (u64::from_be_bytes(b) % span) as u32
    }

    pub fn bytes(&self, stream: u32, index: u64) -> Vec<u8> {
        let mut out = vec![0u8; self.len(stream, index) as usize];
        self.xof(stream, index, b"body").fill(&mut out);
        out
    }

    #[cfg(test)]
    pub fn id(&self, stream: u32, index: u64) -> [u8; 32] {
        *blake3::hash(&self.bytes(stream, index)).as_bytes()
    }
}

/// `[id: 32][len: u32_be][bytes]` (protocol §5 batch upload frame).
pub fn push_frame(out: &mut Vec<u8>, bytes: &[u8]) -> [u8; 32] {
    let id = *blake3::hash(bytes).as_bytes();
    out.extend_from_slice(&id);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    id
}

/// One fetch-batch response frame: `(status, id, payload)`.
pub type Fetched = (u8, [u8; 32], Vec<u8>);

/// Parse a complete fetch-batch body (protocol §5) strictly.
pub fn parse_fetch(mut body: &[u8]) -> anyhow::Result<Vec<Fetched>> {
    let mut out = Vec::new();
    while !body.is_empty() {
        anyhow::ensure!(body.len() >= 37, "partial fetch frame header");
        let status = body[0];
        let id: [u8; 32] = body[1..33].try_into().expect("32");
        let len = u32::from_be_bytes(body[33..37].try_into().expect("4")) as usize;
        anyhow::ensure!(status <= 1, "unknown fetch status {status}");
        anyhow::ensure!(status == 0 || len == 0, "missing frame with payload");
        anyhow::ensure!(body.len() >= 37 + len, "partial fetch payload");
        out.push((status, id, body[37..37 + len].to_vec()));
        body = &body[37 + len..];
    }
    Ok(out)
}

/// Number of segments a greedy append of `records` produces with the
/// server's rotation rule (rotate when `end != 0 && end + rec > SEGMENT`).
pub fn greedy_segments(records: impl IntoIterator<Item = u64>, segment: u64) -> u32 {
    let (mut count, mut end) = (0u32, 0u64);
    for rec in records {
        if count == 0 {
            count = 1;
        }
        if end != 0 && end + rec > segment {
            count += 1;
            end = 0;
        }
        end += rec;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_bounded_and_distinct() {
        let f = Fixture::new(7, 16..=8192);
        let g = Fixture::new(7, 16..=8192);
        let mut seen = std::collections::HashSet::new();
        for i in 0..2000 {
            let b = f.bytes(0, i);
            assert_eq!(b, g.bytes(0, i));
            assert!((16..=8192).contains(&(b.len() as u32)));
            assert_eq!(b.len() as u32, f.len(0, i));
            assert!(seen.insert(f.id(0, i)));
        }
        assert_ne!(f.bytes(0, 1), f.bytes(1, 1));
        assert_ne!(f.bytes(0, 1), Fixture::new(8, 16..=8192).bytes(0, 1));
    }

    #[test]
    fn frames_round_trip_through_strict_fetch_parser() {
        let mut upload = Vec::new();
        let id = push_frame(&mut upload, b"abc");
        assert_eq!(&upload[..32], &id);
        assert_eq!(&upload[32..36], &3u32.to_be_bytes());
        let mut reply = vec![0];
        reply.extend_from_slice(&id);
        reply.extend_from_slice(&3u32.to_be_bytes());
        reply.extend_from_slice(b"abc");
        reply.push(1);
        reply.extend_from_slice(&[9; 32]);
        reply.extend_from_slice(&0u32.to_be_bytes());
        let parsed = parse_fetch(&reply).unwrap();
        assert_eq!(parsed, vec![(0, id, b"abc".to_vec()), (1, [9; 32], vec![])]);
        assert!(parse_fetch(&reply[..reply.len() - 1]).is_err());
        let mut bad = reply.clone();
        bad[37 + 3] = 2;
        assert!(parse_fetch(&bad).is_err());
    }

    #[test]
    fn greedy_rotation_matches_server_rule() {
        assert_eq!(greedy_segments([], 10), 0);
        assert_eq!(greedy_segments([10], 10), 1);
        assert_eq!(greedy_segments([5, 5, 1], 10), 2);
        assert_eq!(greedy_segments([11, 1], 10), 2);
        assert_eq!(greedy_segments([6, 6, 6], 10), 3);
    }
}
