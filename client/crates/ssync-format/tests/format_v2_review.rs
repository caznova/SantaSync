//! P3-C2 review follow-ups: v1-strict unversioned helpers, manifest-backed chunk open and
//! the §5.4 delta policy.

use ssync_format::{
    Error, FileKey, Hash,
    blob::*,
    delta::{
        DeltaBase, DeltaTarget, FingerprintKey, MIN_DELTA_FILE_SIZE, RekeyReason,
        build_delta_entry, chunk_fingerprint, plan_delta,
    },
    record::FileInfo,
};

const V1_MAX: u32 = 8_388_608;
const V2_MAX: u32 = 16_777_216;

#[test]
fn unversioned_helpers_keep_the_v1_contract() {
    assert_eq!(MAX_CHUNK_SIZE, V1_MAX);
    assert_eq!(check_chunk_size(V1_MAX), Ok(()));
    assert_eq!(
        check_chunk_size(V1_MAX + 1),
        Err(Error::Invalid("chunk size"))
    );
    assert_eq!(
        check_chunk_size(MIN_CHUNK_SIZE - 1),
        Err(Error::Invalid("chunk size"))
    );
    const BAD: Error = Error::Invalid("chunk size");
    assert_eq!(chunk_count(1, V2_MAX), Err(BAD));
    assert_eq!(chunk_len(1, V2_MAX, 0), Err(BAD));
    assert_eq!(chunk_byte_range(1, V2_MAX, 0), Err(BAD));
    assert_eq!(chunks_for_range(1, V2_MAX, 0, 1), Err(BAD));
    // The versioned forms accept the v2 bound only for format 2 and refuse unknown versions.
    for v in [0, 1] {
        assert!(check_chunk_size_for_version(V2_MAX, v).is_err());
        assert!(chunks_for_range_for_version(1, V2_MAX, 0, 1, v).is_err());
    }
    assert_eq!(check_chunk_size_for_version(V2_MAX, 2), Ok(()));
    assert_eq!(
        check_chunk_size_for_version(V2_MAX + 1, 2),
        Err(Error::Invalid("chunk size"))
    );
    assert_eq!(
        check_chunk_size_for_version(MIN_CHUNK_SIZE, 3),
        Err(Error::Invalid("format version"))
    );
    let size = 3 * u64::from(V2_MAX) + 7;
    assert_eq!(
        chunks_for_range_for_version(size, V2_MAX, 0, size, 2),
        Ok(0..4)
    );
    assert_eq!(
        chunk_byte_range_for_version(size, V2_MAX, 3, 2),
        Ok(3 * u64::from(V2_MAX)..size)
    );
    // Space reservation follows the envelope of the entry's version.
    assert_eq!(
        max_chunk_blob_len_for_version(10, MIN_CHUNK_SIZE, 0, 1),
        Ok(10 + 41)
    );
    assert_eq!(
        max_chunk_blob_len_for_version(10, MIN_CHUNK_SIZE, 0, 2),
        Ok(10 + 46)
    );
    assert_eq!(CHUNK_V2_OVERHEAD, 46);
}

fn v2_entry(
    chunks: &[(&[u8], u8)],
    keys: &[[u8; 32]],
    vault: &[u8; 16],
) -> (FileInfo, Vec<Vec<u8>>) {
    let cs = MIN_CHUNK_SIZE;
    let size: u64 = chunks.iter().map(|(p, _)| p.len() as u64).sum();
    let mut blobs = Vec::new();
    let mut ids = Vec::new();
    for (plain, slot) in chunks {
        let blob = seal_chunk_v2(
            &FileKey::from_bytes(&keys[usize::from(*slot)]),
            vault,
            cs,
            plain,
            true,
        )
        .unwrap();
        ids.extend_from_slice(&blob_id(&blob));
        blobs.push(blob);
    }
    let file = FileInfo {
        size,
        content_hash: vec![0; 32],
        file_key: keys[0].to_vec(),
        chunk_size: cs,
        chunk_ids: ids,
        format_version: 2,
        key_slots: keys[1..].iter().map(|k| k.to_vec()).collect(),
        chunk_key_slots: chunks.iter().map(|(_, s)| *s).collect(),
        thumb: None,
        media: None,
        chunk_lengths: Vec::new(),
    };
    (file, blobs)
}

#[test]
fn open_file_chunk_selects_slot_key_and_checks_id_and_version() {
    let vault = [9; 16];
    let a = vec![1u8; MIN_CHUNK_SIZE as usize];
    let b = vec![2u8; 100];
    let (file, blobs) = v2_entry(&[(&a, 0), (&b, 1)], &[[1; 32], [2; 32]], &vault);
    assert_eq!(open_file_chunk(&file, &vault, 0, &blobs[0]).unwrap(), a);
    assert_eq!(open_file_chunk(&file, &vault, 1, &blobs[1]).unwrap(), b);
    // Blob id is verified before decryption.
    assert_eq!(
        open_file_chunk(&file, &vault, 0, &blobs[1]),
        Err(Error::HashMismatch)
    );
    assert_eq!(
        open_file_chunk(&file, &vault, 2, &blobs[1]),
        Err(Error::Invalid("chunk index"))
    );
    // The wrong slot key fails authentication.
    let mut wrong = file.clone();
    wrong.chunk_key_slots[1] = 0;
    assert_eq!(
        open_file_chunk(&wrong, &vault, 1, &blobs[1]),
        Err(Error::Authentication)
    );
    // A slot past key_slots has no key.
    wrong.chunk_key_slots[1] = 2;
    assert_eq!(
        open_file_chunk(&wrong, &vault, 1, &blobs[1]),
        Err(Error::Invalid("chunk key slot"))
    );
    // V1 entry, v1 blob: still works; v1 entry naming a v2 blob is refused.
    let key = FileKey::from_bytes(&[5; 32]);
    let v1_blob = seal_chunk(&key, 0, 3, MIN_CHUNK_SIZE, b"abc").unwrap();
    let mut v1 = FileInfo::default();
    v1.size = 3;
    v1.content_hash = vec![0; 32];
    v1.file_key = vec![5; 32];
    v1.chunk_size = MIN_CHUNK_SIZE;
    v1.chunk_ids = blob_id(&v1_blob).to_vec();
    assert_eq!(open_file_chunk(&v1, &vault, 0, &v1_blob).unwrap(), b"abc");
    let v2_blob = seal_chunk_v2(&key, &vault, MIN_CHUNK_SIZE, b"abc", false).unwrap();
    v1.chunk_ids = blob_id(&v2_blob).to_vec();
    assert_eq!(
        open_file_chunk(&v1, &vault, 0, &v2_blob),
        Err(Error::Invalid("chunk format version"))
    );
}

const CS: u32 = 1 << 20; // 1 MiB chunks: a 16 MiB file has 16 chunks.

fn fps(n: usize, changed: &[usize]) -> Vec<Hash> {
    (0..n)
        .map(|i| {
            let tag = if changed.contains(&i) { 0xff } else { 0 };
            chunk_fingerprint(&[i as u8, tag])
        })
        .collect()
}

fn base_file(n: usize, size: u64, slots: usize) -> FileInfo {
    FileInfo {
        size,
        content_hash: vec![0; 32],
        file_key: vec![1; 32],
        chunk_size: CS,
        chunk_ids: (0..n).flat_map(|i| [i as u8; 32]).collect(),
        format_version: 2,
        key_slots: vec![vec![2; 32]; slots],
        chunk_key_slots: if slots == 0 {
            vec![]
        } else {
            vec![slots as u8; n]
        },
        thumb: None,
        media: None,
        chunk_lengths: Vec::new(),
    }
}

#[test]
fn delta_policy_enforces_every_full_rekey_trigger() {
    let node = [7; 16];
    let key = FingerprintKey {
        node_id: node,
        node_seq: 42,
    };
    let size = 16 * u64::from(CS);
    let base = base_file(16, size, 0);
    let base_fps = fps(16, &[]);
    let new_fps = fps(16, &[3, 4]);
    let target = DeltaTarget {
        node_id: node,
        size,
        chunk_size: CS,
        content_hash: [9; 32],
        fingerprints: &new_fps,
    };
    let b = Some(DeltaBase { key, file: &base });
    let plan = plan_delta(true, target, b, (key, &base_fps)).unwrap();
    assert_eq!(plan.reuse().iter().filter(|p| p.is_none()).count(), 2);
    assert_eq!(plan.reuse()[0], Some(0));
    assert_eq!(plan.reuse()[3], None);
    let mut uploaded = [None; 16];
    uploaded[3] = Some([0xac; 32]);
    uploaded[4] = Some([0xad; 32]);
    let entry = build_delta_entry(
        DeltaBase { key, file: &base },
        target,
        &plan,
        &uploaded,
        &FileKey::from_bytes(&[3; 32]),
    )
    .unwrap();
    assert_eq!(entry.chunk_key_slots[0], 0);
    assert_eq!(entry.chunk_id(0), base.chunk_id(0));
    assert_eq!(entry.chunk_key_slots[3], 1);
    assert_eq!(entry.chunk_id(3), uploaded[3]);

    // Opt-in.
    assert_eq!(
        plan_delta(false, target, b, (key, &base_fps)).err(),
        Some(RekeyReason::DeltaDisabled)
    );
    // Same node, and a base must exist.
    assert_eq!(
        plan_delta(true, target, None, (key, &base_fps)).err(),
        Some(RekeyReason::NoSameNodeBase)
    );
    let other = DeltaTarget {
        node_id: [8; 16],
        ..target
    };
    let other_key = FingerprintKey {
        node_id: [8; 16],
        ..key
    };
    assert_eq!(
        plan_delta(true, other, b, (other_key, &base_fps)).err(),
        Some(RekeyReason::NoSameNodeBase)
    );
    // V1 base chunks are never reused as v2.
    let mut v1 = base.clone();
    v1.format_version = 1;
    assert_eq!(
        plan_delta(
            true,
            target,
            Some(DeltaBase { key, file: &v1 }),
            (key, &base_fps)
        )
        .err(),
        Some(RekeyReason::BaseNotV2)
    );
    // < 8 MiB.
    let small_fps = fps(8, &[]);
    let small = DeltaTarget {
        size: MIN_DELTA_FILE_SIZE - 1,
        fingerprints: &small_fps,
        ..target
    };
    assert_eq!(
        plan_delta(true, small, b, (key, &base_fps)).err(),
        Some(RekeyReason::TooSmall)
    );
    let exact_fps = fps(8, &[]);
    let exact = DeltaTarget {
        size: MIN_DELTA_FILE_SIZE,
        fingerprints: &exact_fps,
        ..target
    };
    assert!(plan_delta(true, exact, b, (key, &base_fps)).is_ok());
    // key_slots.len() >= 16 in the base.
    let full = base_file(16, size, 16);
    assert_eq!(
        plan_delta(
            true,
            target,
            Some(DeltaBase { key, file: &full }),
            (key, &base_fps)
        )
        .err(),
        Some(RekeyReason::SlotsFull)
    );
    let fifteen = base_file(16, size, 15);
    assert!(
        plan_delta(
            true,
            target,
            Some(DeltaBase {
                key,
                file: &fifteen
            }),
            (key, &base_fps)
        )
        .is_ok()
    );
    // > 50% changed; exactly half is still delta.
    let half: Vec<usize> = (0..8).collect();
    let half_fps = fps(16, &half);
    assert!(
        plan_delta(
            true,
            DeltaTarget {
                fingerprints: &half_fps,
                ..target
            },
            b,
            (key, &base_fps)
        )
        .is_ok()
    );
    let most_fps = fps(16, &(0..9).collect::<Vec<_>>());
    assert_eq!(
        plan_delta(
            true,
            DeltaTarget {
                fingerprints: &most_fps,
                ..target
            },
            b,
            (key, &base_fps)
        )
        .err(),
        Some(RekeyReason::TooManyChanged)
    );
    // Only fingerprints cached for the authenticated base version may drive reuse.
    let stale = FingerprintKey {
        node_seq: 41,
        ..key
    };
    assert_eq!(
        plan_delta(true, target, b, (stale, &base_fps)).err(),
        Some(RekeyReason::StaleFingerprints)
    );
    assert_eq!(
        plan_delta(true, target, b, (key, &base_fps[..15])).err(),
        Some(RekeyReason::StaleFingerprints)
    );
    assert_eq!(
        plan_delta(
            true,
            DeltaTarget {
                fingerprints: &new_fps[..15],
                ..target
            },
            b,
            (key, &base_fps)
        )
        .err(),
        Some(RekeyReason::NewLayout)
    );
}

#[test]
fn delta_reuse_requires_the_new_entrys_chunk_length() {
    let node = [7; 16];
    let key = FingerprintKey {
        node_id: node,
        node_seq: 1,
    };
    // Base: 9 full chunks + a 5-byte tail; new file grows that tail.
    let base_size = 9 * u64::from(CS) + 5;
    let base = base_file(10, base_size, 0);
    let base_fps = fps(10, &[]);
    let new_size = base_size + 1;
    let target = DeltaTarget {
        node_id: node,
        size: new_size,
        chunk_size: CS,
        content_hash: [9; 32],
        fingerprints: &base_fps,
    };
    let plan = plan_delta(
        true,
        target,
        Some(DeltaBase { key, file: &base }),
        (key, &base_fps),
    )
    .unwrap();
    assert_eq!(
        plan.reuse()[9],
        None,
        "a tail of a different length is never reused"
    );
    assert!(
        plan.reuse()[..9]
            .iter()
            .enumerate()
            .all(|(i, p)| *p == Some(i as u64))
    );
}

#[test]
fn build_delta_entry_binds_reuse_to_base_and_target() {
    let size = 16 * u64::from(CS);
    let file = base_file(16, size, 15);
    let key = FingerprintKey {
        node_id: [7; 16],
        node_seq: 42,
    };
    let base = DeltaBase { key, file: &file };
    let old = fps(16, &[]);
    let new = fps(16, &(0..8).collect::<Vec<_>>());
    let target = DeltaTarget {
        node_id: key.node_id,
        size,
        chunk_size: CS,
        content_hash: [9; 32],
        fingerprints: &new,
    };
    let plan = plan_delta(true, target, Some(base), (key, &old)).unwrap();
    let mut fresh = vec![None; 16];
    for (i, id) in fresh[..8].iter_mut().enumerate() {
        *id = Some([0xaa + i as u8; 32]);
    }
    let fk = FileKey::from_bytes(&[0x33; 32]);
    let build = |b, t| build_delta_entry(b, t, &plan, &fresh, &fk);
    let entry = build(base, target).unwrap();
    assert_eq!(entry.content_hash, target.content_hash);
    assert_eq!(entry.file_key, file.file_key);
    assert_eq!(entry.key_slots.len(), 16);
    assert_eq!(entry.chunk_key_slots[5], 16);
    assert_eq!(entry.chunk_id(5), fresh[5]);
    assert_eq!(entry.key_for_chunk(5).unwrap().as_bytes(), &[0x33; 32]);
    assert_eq!(entry.chunk_key_slots[8], 15);
    assert_eq!(entry.chunk_id(8), file.chunk_id(8));
    assert_eq!(entry.key_for_chunk(8).unwrap().as_bytes(), &[2; 32]);

    let mut substituted = file.clone();
    substituted.chunk_ids[8 * 32] ^= 1;
    let mut malformed = file.clone();
    malformed.chunk_key_slots.pop();
    for other in [
        DeltaBase {
            file: &substituted,
            ..base
        },
        DeltaBase {
            file: &malformed,
            ..base
        },
        DeltaBase {
            key: FingerprintKey {
                node_seq: 41,
                ..key
            },
            ..base
        },
        DeltaBase {
            key: FingerprintKey {
                node_id: [8; 16],
                ..key
            },
            ..base
        },
    ] {
        assert!(build(other, target).is_err());
    }
    for other in [
        DeltaTarget {
            node_id: [8; 16],
            ..target
        },
        DeltaTarget {
            content_hash: [0; 32],
            ..target
        },
        DeltaTarget {
            size: size - 1,
            ..target
        },
        DeltaTarget {
            chunk_size: CS * 2,
            ..target
        },
        DeltaTarget {
            fingerprints: &old,
            ..target
        },
    ] {
        assert!(build(base, other).is_err());
    }
    fresh[8] = Some([1; 32]);
    assert!(build_delta_entry(base, target, &plan, &fresh, &fk).is_err());
}
