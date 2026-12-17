use super::*;
use crate::blob::MIN_CHUNK_SIZE;

#[test]
fn authenticated_payload_must_be_one_complete_bounded_frame() {
    let key = FileKey::from_bytes(&[7; 32]);
    let vault = [8; 16];
    let expected = 1024;
    let open = |payload: &[u8]| {
        let aad = aad(&vault, 1, expected);
        let mut prefix = [2; 6];
        prefix[1..].copy_from_slice(&aad[30..]);
        let blob = crypto::seal_prefixed(
            key.as_bytes(),
            FreshNonce::new().unwrap(),
            &aad,
            payload,
            &prefix,
        )
        .unwrap();
        open_chunk_v2(&key, &vault, expected as usize, MIN_CHUNK_SIZE, &blob)
    };
    // One RLE block, no content-size hint, 64 KiB window (RFC 8878).
    let bounded = |n: u32| {
        let mut bytes = ZSTD_MAGIC.to_vec();
        bytes.extend_from_slice(&[0, 6 << 3]);
        bytes.extend_from_slice(&((n << 3) | 3).to_le_bytes()[..3]);
        bytes.push(0);
        bytes
    };
    assert!(open(&bounded(1024)).is_ok());
    let good = bounded(1024);
    assert!(open(&good[..good.len() - 1]).is_err());
    assert!(open(&[good.as_slice(), &[0]].concat()).is_err());
    assert!(open(&[good.as_slice(), &bounded(0)].concat()).is_err());
    assert!(open(&bounded(1023)).is_err());
    assert!(open(&bounded(1025)).is_err());
    let mut huge_window = good;
    huge_window[5] += 1;
    assert!(open(&huge_window).is_err());
}
