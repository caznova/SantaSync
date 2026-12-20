use prost::Message;
use ssync_format::{
    Error, FileKey, LogKey,
    blob::*,
    index::{InvalidOp, validate_put},
    record::{
        FileInfo, LogRecord, MAX_RECORD_PLAINTEXT_V2, NodeKind, Op, PutNode, checked_encoded_len,
        open_record, seal_record, seal_record_v2,
    },
};

#[test]
fn adaptive_tiers_and_actual_manifest_limits() {
    let threshold = 256 << 20;
    let tib = 1 << 40;
    for framed in [false, true] {
        assert_eq!(adaptive_chunk_size(threshold - 1, framed), Ok(4 << 20));
        assert_eq!(adaptive_chunk_size(threshold, framed), Ok(8 << 20));
        assert_eq!(adaptive_chunk_size(tib, framed), Ok(8 << 20));
        assert_eq!(
            adaptive_chunk_size(2 * tib + 1, framed),
            Err(Error::FileTooLarge)
        );
        assert_eq!(
            adaptive_chunk_size(u64::MAX, framed),
            Err(Error::FileTooLarge)
        );
    }
    for size in [tib + 1, 2 * tib] {
        assert_eq!(adaptive_chunk_size(size, false), Err(Error::FileTooLarge));
        assert_eq!(adaptive_chunk_size(size, true), Ok(16 << 20));
    }
    for (size, chunk, framed) in [(tib, 8 << 20, false), (2 * tib, 16 << 20, true)] {
        assert_eq!(writer_chunk_count_v2(size, chunk, framed), Ok(131_072));
        assert_eq!(
            writer_chunk_count_v2(size + 1, chunk, framed),
            Err(Error::FileTooLarge)
        );
        assert_eq!(
            chunk_len_for_version(size, chunk, 131_071, 2),
            Ok(chunk as usize)
        );
    }
    assert_eq!(writer_chunk_count_v2(tib + 1, 16 << 20, true), Ok(65_537));
    assert!(writer_chunk_count_v2(0, 0, true).is_err());
    assert_eq!(CHUNK_V2_OVERHEAD + (16 << 20), 16_777_262);
    assert_eq!(
        writer_chunk_count_v2(16_777_216 - 46, 16 << 20, false),
        Ok(1)
    );
    assert_eq!(
        writer_chunk_count_v2(16_777_216 - 45, 16 << 20, false),
        Err(Error::FileTooLarge)
    );
}

#[test]
fn compression_policy_and_version_dispatch() {
    let mut random = [0u8; 4096];
    blake3::Hasher::new().finalize_xof().fill(&mut random);
    assert!(!is_likely_compressible(None, None, &random));
    assert!(!is_likely_compressible(Some("Photo.JpG"), None, &[]));
    assert!(!is_likely_compressible(None, None, b"RIFF....WEBP"));
    assert!(!is_likely_compressible(None, Some("video/mp4"), &[]));
    assert!(is_likely_compressible(Some("notes.txt"), None, &[0; 4096]));
    let key = FileKey::from_bytes(&[3; 32]);
    let vault = [1; 16];
    let cs = MIN_CHUNK_SIZE;
    // A sample with some savings, but less than the 10% threshold.
    random[3900..].fill(0);
    let n = zstd::bulk::compress(&random, 3).unwrap().len();
    assert!(n < random.len() && n * 10 >= random.len() * 9);
    for (plain, try_compress, flag) in [
        (&random[..], true, 0),
        (&[0; 4096][..], true, 1),
        (&[0; 4096][..], false, 0),
    ] {
        let mut frame = seal_chunk_v2(&key, &vault, cs, plain, try_compress).unwrap();
        assert_eq!(frame[1], flag);
        assert_eq!(
            open_chunk_any(&key, &vault, 0, plain.len() as u64, cs, &frame).unwrap(),
            plain
        );
        assert_eq!(
            open_chunk_v2(&key, &[2; 16], plain.len(), cs, &frame),
            Err(Error::Authentication)
        );
        assert_eq!(
            open_chunk_for_version(&key, &vault, 1, 0, plain.len() as u64, cs, &frame),
            Err(Error::Invalid("chunk format version"))
        );
        frame[1] |= 2;
        assert_eq!(
            open_chunk_v2(&key, &vault, plain.len(), cs, &frame),
            Err(Error::Invalid("chunk v2 flags"))
        );
    }
    let frame = seal_chunk(&key, 0, 1, cs, b"x").unwrap();
    assert_eq!(
        open_chunk_any(&key, &vault, 0, 1, cs, &frame).unwrap(),
        b"x"
    );
    assert_eq!(
        open_chunk_for_version(&key, &vault, 0, 0, 1, cs, &frame).unwrap(),
        b"x"
    );
    assert_eq!(
        open_chunk_for_version(&key, &vault, 2, 0, 1, cs, &frame),
        Err(Error::Invalid("chunk format version"))
    );
    assert!(open_chunk_any(&key, &vault, 0, 1, cs, &[]).is_err());
}

fn put() -> PutNode {
    let file = FileInfo {
        size: 1,
        chunk_size: MIN_CHUNK_SIZE,
        content_hash: vec![1; 32],
        chunk_ids: vec![1; 32],
        file_key: vec![123; 32],
        format_version: 2,
        key_slots: vec![vec![234; 32]],
        chunk_key_slots: vec![1],
        thumb: None,
        media: None,
     chunk_lengths: Vec::new() };
    PutNode {
        id: vec![1; 16],
        parent_id: vec![0; 16],
        name: "notes".into(),
        kind: NodeKind::File as i32,
        file: Some(file),
        ..Default::default()
    }
}

#[test]
fn max_tiers_fit_with_all_slots_but_metadata_must_fit_too() {
    let key = LogKey::from_bytes(&[7; 32]);
    let (vault, id) = ([3; 16], [5; 16]);
    for (size, framed) in [(1 << 40, false), (2 << 40, true)] {
        let mut node = put();
        let f = node.file.as_mut().unwrap();
        f.size = size;
        f.chunk_size = adaptive_chunk_size(size, framed).unwrap();
        f.chunk_ids.resize(131_072 * 32, 1);
        f.key_slots.resize(16, vec![2; 32]);
        f.chunk_key_slots.resize(131_072, 16);
        let fields_len = f.encoded_len();
        let keys = std::mem::take(&mut f.key_slots);
        let slots = std::mem::take(&mut f.chunk_key_slots);
        let ids = std::mem::take(&mut f.chunk_ids);
        assert_eq!(fields_len - f.encoded_len(), 4_325_929);
        (f.key_slots, f.chunk_key_slots, f.chunk_ids) = (keys, slots, ids);
        let mut record = LogRecord {
            device_id: vec![1; 16],
            ops: vec![Op::put(node)],
            ..Default::default()
        };
        assert!(seal_record(&key, &vault, &id, &record).is_err());
        if framed {
            assert_eq!(
                seal_record_v2(&key, &vault, &id, &record, false),
                Err(Error::FileTooLarge)
            );
        }
        let seal = |r: &LogRecord| seal_record_v2(&key, &vault, &id, r, framed);
        let overhead = record.encoded_len() + 1 + 3; // Device name tag and length.
        record.device_name = "x".repeat(MAX_RECORD_PLAINTEXT_V2 - overhead);
        assert_eq!(checked_encoded_len(&record), Some(6_291_456));
        let wire = seal(&record).unwrap();
        assert_eq!(wire.len(), 6_291_456 + 41);
        assert_eq!(wire[0], 1);
        assert_eq!(open_record(&key, &vault, &id, &wire).unwrap(), record);
        record.device_name.push('x');
        assert_eq!(
            seal(&record),
            Err(Error::Invalid("record: plaintext too large"))
        );
        let Some(ssync_format::record::op::Kind::Put(node)) = &mut record.ops[0].kind else {
            unreachable!()
        };
        node.file.as_mut().unwrap().size += 1;
        assert_eq!(seal(&record), Err(Error::FileTooLarge));
    }
}

#[test]
fn reader_chunk_size_bounds_follow_file_info_version() {
    for version in 0..=2 {
        let mut node = put();
        let f = node.file.as_mut().unwrap();
        f.format_version = version;
        f.key_slots.clear();
        f.chunk_key_slots.clear();
        let max = if version == 2 { 16 << 20 } else { 8 << 20 };
        for (size, ok) in [
            (65_535, false),
            (65_536, true),
            (max, true),
            (max + 1, false),
        ] {
            node.file.as_mut().unwrap().chunk_size = size;
            assert_eq!(
                validate_put(&node).map(|_| ()),
                if ok {
                    Ok(())
                } else {
                    Err(InvalidOp::ChunkSize)
                }
            );
        }
    }
    let key = FileKey::from_bytes(&[3; 32]);
    assert_eq!(
        seal_chunk(&key, 0, 1, 16 << 20, b"x"),
        Err(Error::Invalid("chunk size"))
    );
    assert_eq!(
        open_chunk(&key, 0, 1, 16 << 20, &[]),
        Err(Error::Invalid("chunk size"))
    );
    assert_eq!(
        chunk_count_for_version((2 << 40) + 1, 16 << 20, 2),
        Ok(131_073)
    );
}

#[test]
fn keys_round_trip_select_and_redact() {
    let p = put();
    assert!(validate_put(&p).is_ok());
    let file = p.file.unwrap();
    let mut decoded = FileInfo::decode(file.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded, file);
    assert!(decoded.is_v2());
    let debug = format!("{decoded:?}");
    assert!(!debug.contains("234") && !debug.contains("123") && debug.contains("[1 REDACTED]"));
    assert_eq!(decoded.key_for_chunk(0).unwrap().as_bytes(), &[234; 32]);
    assert!(decoded.key_for_chunk(1).is_none());
    decoded.chunk_key_slots.clear();
    assert_eq!(decoded.key_for_chunk(0).unwrap().as_bytes(), &[123; 32]);
    decoded.clear();
    assert_eq!(decoded, FileInfo::default());
    assert!(!FileInfo::should_rekey_compact(15, 5, 10));
    assert!(FileInfo::should_rekey_compact(16, 0, 0));
    assert!(FileInfo::should_rekey_compact(0, 6, 10));
    assert!(FileInfo::should_rekey_compact(0, usize::MAX, usize::MAX));
}

#[test]
fn manifest_admission_enforces_slot_shape() {
    for (version, keys, map, err) in [
        (3, vec![], vec![], InvalidOp::FormatVersion),
        (1, vec![vec![0; 32]], vec![], InvalidOp::KeySlots),
        (0, vec![], vec![0], InvalidOp::ChunkKeySlots),
        (2, vec![vec![0; 32]; 17], vec![], InvalidOp::KeySlots),
        (2, vec![vec![0; 31]], vec![], InvalidOp::KeySlots),
        (2, vec![], vec![0, 0], InvalidOp::ChunkKeySlots),
        (2, vec![vec![0; 32]], vec![2], InvalidOp::ChunkKeySlots),
    ] {
        let mut p = put();
        let f = p.file.as_mut().unwrap();
        f.format_version = version;
        f.key_slots = keys;
        f.chunk_key_slots = map;
        assert_eq!(validate_put(&p), Err(err));
    }
}
