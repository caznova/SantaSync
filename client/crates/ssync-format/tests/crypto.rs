//! Round trips and tamper cases for the header, blobs and records, through the public API only.

use ssync_format::{
    Error, FileKey, LogRecord, NodeKind, Op, PutNode, RecoveryKey, VaultHeader, blob, chunk_len,
    chunks_for_range, open_chunk, open_record, open_thumb, record::FileInfo, seal_chunk,
    seal_record, seal_thumb,
};

const CS: u32 = 65_536;

fn fk() -> FileKey {
    FileKey::from_bytes(&[7; 32])
}

fn flip_each_byte(bytes: &[u8], mut check: impl FnMut(&[u8])) {
    for i in 0..bytes.len() {
        for bit in [0x01u8, 0x80] {
            let mut t = bytes.to_vec();
            t[i] ^= bit;
            check(&t);
        }
    }
}

// ---------- header ----------

fn json(header: &VaultHeader) -> serde_json::Value {
    serde_json::from_slice(&header.to_json().unwrap()).unwrap()
}

fn parse(v: &serde_json::Value) -> ssync_format::Result<VaultHeader> {
    VaultHeader::from_json(&serde_json::to_vec(v).unwrap())
}

/// Real writer parameters (64 MiB, t=3): about 20 s per Argon2 run in a debug build, so this test
/// does the minimum (5 runs). Tamper and wrong-password cases with cheap parameters live in the
/// unit tests of src/header.rs.
#[test]
fn header_lifecycle_with_writer_parameters() {
    let password = "correct horse \u{e9}";
    let (header, mk, rk) = VaultHeader::create(password).unwrap();
    let v = json(&header);
    assert_eq!(v["format"], "ssync-vault");
    assert_eq!(v["version"], 1);
    assert_eq!(v["kdf"]["alg"], "argon2id");
    assert_eq!(v["kdf"]["version"], 19);
    assert_eq!(v["kdf"]["m_kib"], 65536);
    assert_eq!(v["kdf"]["t"], 3);
    assert_eq!(v["kdf"]["p"], 1);
    assert_eq!(v["vault_id"].as_str().unwrap().len(), 32);
    assert_eq!(v["kdf"]["salt"].as_str().unwrap().len(), 32);
    assert_eq!(v["check"].as_str().unwrap().len(), 64);
    for w in ["wrap_password", "wrap_recovery"] {
        assert_eq!(v[w]["nonce"].as_str().unwrap().len(), 48);
        assert_eq!(v[w]["ct"].as_str().unwrap().len(), 96);
    }
    assert_ne!(v["wrap_password"]["nonce"], v["wrap_recovery"]["nonce"]);

    // JSON round trip, then open with the NFD spelling of the same password.
    let reread = parse(&v).unwrap();
    assert_eq!(reread.vault_id(), header.vault_id());
    assert_eq!(
        reread
            .open_with_password("correct horse e\u{301}")
            .unwrap()
            .as_bytes(),
        mk.as_bytes()
    );

    // Recovery key: text round trip, tolerant parse.
    let text = rk.to_text();
    assert_eq!(text.len(), 52 + 12);
    let mut pasted = zeroize::Zeroizing::new(String::with_capacity(text.len()));
    pasted.extend(text.chars().map(|c| {
        if c == '-' {
            ' '
        } else {
            c.to_ascii_lowercase()
        }
    }));
    let rk2 = RecoveryKey::parse(&pasted).unwrap();
    assert_eq!(
        reread.open_with_recovery_key(&rk2).unwrap().as_bytes(),
        mk.as_bytes()
    );
    assert_eq!(
        reread
            .open_with_recovery_key(&RecoveryKey::from_bytes(&[1; 32]))
            .unwrap_err(),
        Error::WrongRecoveryKey
    );

    // Change password: fresh salt and nonce, recovery wrap untouched.
    let changed = header.change_password(password, "new pw").unwrap();
    let cv = json(&changed);
    assert_eq!(cv["vault_id"], v["vault_id"]);
    assert_eq!(cv["wrap_recovery"], v["wrap_recovery"]);
    assert_eq!(cv["kdf"]["m_kib"], 65536);
    assert_ne!(cv["kdf"]["salt"], v["kdf"]["salt"]);
    assert_ne!(cv["check"], v["check"]);
    assert_ne!(cv["wrap_password"]["nonce"], v["wrap_password"]["nonce"]);
    assert_eq!(
        changed.open_with_password("new pw").unwrap().as_bytes(),
        mk.as_bytes()
    );
    assert_eq!(
        changed.open_with_recovery_key(&rk).unwrap().as_bytes(),
        mk.as_bytes()
    );
}

fn header_template() -> serde_json::Value {
    serde_json::json!({
        "format": "ssync-vault",
        "version": 1,
        "vault_id": "00112233445566778899aabbccddeeff",
        "kdf": { "alg": "argon2id", "version": 19, "m_kib": 65536, "t": 3, "p": 1,
                 "salt": "000102030405060708090a0b0c0d0e0f" },
        "wrap_password": { "nonce": "11".repeat(24), "ct": "22".repeat(48) },
        "wrap_recovery": { "nonce": "33".repeat(24), "ct": "44".repeat(48) },
        "check": "55".repeat(32),
    })
}

#[test]
fn header_rejects_unknown_or_out_of_range_before_kdf() {
    assert!(parse(&header_template()).is_ok());
    let bad: Vec<(&str, &str, serde_json::Value)> = vec![
        ("", "format", "ssync-other".into()),
        ("", "version", 2.into()),
        ("kdf", "alg", "argon2i".into()),
        ("kdf", "version", 16.into()),
        ("kdf", "m_kib", 16383.into()),
        ("kdf", "m_kib", 262_145.into()),
        ("kdf", "m_kib", 4_294_967_295u64.into()),
        ("kdf", "t", 0.into()),
        ("kdf", "t", 9.into()),
        ("kdf", "p", 0.into()),
        ("kdf", "p", 5.into()),
        ("kdf", "salt", "0011".into()),
        ("", "vault_id", "zz".repeat(16).into()),
        ("", "check", "55".repeat(31).into()),
        ("wrap_password", "ct", "22".repeat(47).into()),
        ("wrap_recovery", "nonce", "33".repeat(23).into()),
    ];
    for (obj, key, value) in bad {
        let mut v = header_template();
        if obj.is_empty() {
            v[key] = value.clone();
        } else {
            v[obj][key] = value.clone();
        }
        let start = std::time::Instant::now();
        assert_eq!(
            parse(&v).unwrap_err(),
            Error::InvalidHeader,
            "{obj}.{key} = {value}"
        );
        assert!(
            start.elapsed().as_millis() < 500,
            "validation must not run the KDF"
        );
    }
    // Boundaries are accepted.
    for (m, t, p) in [(16384, 1, 1), (262_144, 8, 4)] {
        let mut v = header_template();
        v["kdf"]["m_kib"] = m.into();
        v["kdf"]["t"] = t.into();
        v["kdf"]["p"] = p.into();
        assert!(parse(&v).is_ok());
    }
    assert_eq!(
        VaultHeader::from_json(b"not json").unwrap_err(),
        Error::InvalidHeader
    );
    for required in ["wrap_recovery", "check"] {
        let mut v = header_template();
        v.as_object_mut().unwrap().remove(required);
        assert_eq!(parse(&v).unwrap_err(), Error::InvalidHeader);
    }
}

#[test]
fn small_header_wrong_password_is_wrong_password() {
    // m_kib at the minimum keeps this fast; the wrap bytes are junk so every password is wrong.
    let mut v = header_template();
    v["kdf"]["m_kib"] = 16384.into();
    v["kdf"]["t"] = 1.into();
    assert_eq!(
        parse(&v).unwrap().open_with_password("x").unwrap_err(),
        Error::WrongPassword
    );
}

#[test]
fn recovery_text_format_and_parse() {
    let rk = RecoveryKey::from_bytes(&[0xff; 32]);
    let text = rk.to_text();
    let groups: Vec<&str> = text.split('-').collect();
    assert_eq!(groups.len(), 13);
    assert!(groups.iter().all(|g| g.len() == 4));
    assert!(
        text.chars()
            .all(|c| c == '-' || c.is_ascii_uppercase() || ('2'..='7').contains(&c))
    );
    assert_eq!(RecoveryKey::parse(&text).unwrap().as_bytes(), rk.as_bytes());
    let compact: String = text.chars().filter(|&c| c != '-').collect();
    assert_eq!(
        RecoveryKey::parse(&compact).unwrap().as_bytes(),
        rk.as_bytes()
    );
    assert_eq!(
        RecoveryKey::parse(&format!("  {}  ", text.to_lowercase()))
            .unwrap()
            .as_bytes(),
        rk.as_bytes()
    );
    assert_eq!(
        RecoveryKey::parse(&compact[..51]).unwrap_err(),
        Error::InvalidRecoveryText
    );
    assert_eq!(
        RecoveryKey::parse(&format!("{compact}A")).unwrap_err(),
        Error::InvalidRecoveryText
    );
    assert_eq!(
        RecoveryKey::parse(&compact.replace('7', "1")).unwrap_err(),
        Error::InvalidRecoveryText
    );
    assert_eq!(
        RecoveryKey::parse(&format!("{}=", &compact[..51])).unwrap_err(),
        Error::InvalidRecoveryText
    );
    assert_eq!(
        RecoveryKey::parse("").unwrap_err(),
        Error::InvalidRecoveryText
    );
    // RFC 4648 known answer: 32 zero bytes are 52 'A's.
    let zero = RecoveryKey::from_bytes(&[0; 32]);
    assert_eq!(zero.to_text().replace('-', ""), "A".repeat(52));
    assert_eq!(format!("{rk:?}"), "RecoveryKey([REDACTED])");
}

#[test]
fn recovery_text_accepts_only_documented_separators() {
    let zero = RecoveryKey::from_bytes(&[0; 32]);
    let compact = zero.to_text().replace('-', "");
    for (separator, accepted) in [
        (' ', true),
        ('-', true),
        ('\t', true),
        ('\n', true),
        ('\r', true),
        ('\x0b', false),
        ('\x0c', false),
        ('\0', false),
        ('\u{85}', false),
        ('\u{a0}', false),
        ('\u{2003}', false),
        ('\u{2028}', false),
    ] {
        let text = format!("{}{separator}{}", &compact[..4], &compact[4..]);
        assert_eq!(
            RecoveryKey::parse(&text).is_ok(),
            accepted,
            "separator {separator:?}"
        );
    }
}

// ---------- chunks ----------

#[test]
fn chunk_round_trip_and_lengths() {
    let size = u64::from(CS) * 2 + 10;
    let data: Vec<u8> = (0..size).map(|i| (i % 253) as u8).collect();
    for (i, piece) in data.chunks(CS as usize).enumerate() {
        let i = i as u64;
        assert_eq!(chunk_len(size, CS, i).unwrap(), piece.len());
        let blob_bytes = seal_chunk(&fk(), i, size, CS, piece).unwrap();
        assert_eq!(blob_bytes.len(), piece.len() + blob::ENVELOPE_OVERHEAD);
        assert_eq!(blob_bytes[0], 1);
        let id = blob::blob_id(&blob_bytes);
        blob::verify_blob_id(&blob_bytes, &id).unwrap();
        assert_eq!(open_chunk(&fk(), i, size, CS, &blob_bytes).unwrap(), piece);
        // Fresh nonce each time.
        assert_ne!(seal_chunk(&fk(), i, size, CS, piece).unwrap(), blob_bytes);
    }
    // Wrong plaintext length for the index is refused on seal.
    assert!(seal_chunk(&fk(), 2, size, CS, &[0; 11]).is_err());
    assert!(seal_chunk(&fk(), 3, size, CS, &[0; 1]).is_err());
    assert!(seal_chunk(&fk(), 0, size, 1000, &data[..1000]).is_err());
    let h = blob::content_hash(&data);
    blob::verify_content_hash(&h, &h).unwrap();
    assert_eq!(
        blob::verify_content_hash(&h, &[0; 32]).unwrap_err(),
        Error::HashMismatch
    );
}

#[test]
fn chunk_tamper_and_wrong_aad_fail() {
    let size = u64::from(CS) + 100;
    let plain = vec![42u8; 100];
    let sealed = seal_chunk(&fk(), 1, size, CS, &plain).unwrap();
    flip_each_byte(&sealed, |t| {
        let err = open_chunk(&fk(), 1, size, CS, t).unwrap_err();
        assert!(err.is_corruption(), "{err:?}");
        assert_eq!(
            blob::verify_blob_id(t, &blob::blob_id(&sealed)).unwrap_err(),
            Error::HashMismatch
        );
    });
    // Wrong version byte.
    let mut v2 = sealed.clone();
    v2[0] = 2;
    assert_eq!(
        open_chunk(&fk(), 1, size, CS, &v2).unwrap_err(),
        Error::Invalid("v1 envelope")
    );
    // Truncated and extended.
    for n in [0, 1, 25, 40, sealed.len() - 1] {
        assert!(open_chunk(&fk(), 1, size, CS, &sealed[..n]).is_err());
    }
    let mut longer = sealed.clone();
    longer.push(0);
    assert!(open_chunk(&fk(), 1, size, CS, &longer).is_err());
    // Wrong key.
    assert_eq!(
        open_chunk(&FileKey::from_bytes(&[8; 32]), 1, size, CS, &sealed).unwrap_err(),
        Error::Authentication
    );
    // Wrong chunk index (same expected length) and wrong file size (same last-chunk length).
    let size2 = 3 * u64::from(CS) + 100;
    let a = seal_chunk(&fk(), 1, size2, CS, &vec![1; CS as usize]).unwrap();
    assert_eq!(
        open_chunk(&fk(), 0, size2, CS, &a).unwrap_err(),
        Error::Authentication
    );
    assert_eq!(
        open_chunk(&fk(), 2, size2, CS, &a).unwrap_err(),
        Error::Authentication
    );
    assert_eq!(
        open_chunk(&fk(), 1, size2 + 1, CS, &a).unwrap_err(),
        Error::Authentication
    );
    assert_eq!(
        open_chunk(&fk(), 1, size2 - 1, CS, &a).unwrap_err(),
        Error::Authentication
    );
    // Chunk size changes the expected length or index validity.
    assert!(open_chunk(&fk(), 1, size, CS * 2, &sealed).is_err());
    // Index past the end.
    assert!(open_chunk(&fk(), 2, size, CS, &sealed).is_err());
    // A thumbnail blob is not a chunk, even with the right length.
    let thumb = seal_thumb(&fk(), &plain).unwrap();
    assert_eq!(
        open_chunk(&fk(), 1, size, CS, &thumb).unwrap_err(),
        Error::Authentication
    );
}

#[test]
fn range_helpers() {
    let cs = u64::from(CS);
    assert_eq!(chunks_for_range(0, CS, 0, 100).unwrap(), 0..0);
    assert_eq!(chunks_for_range(10, CS, 0, 0).unwrap(), 0..0);
    assert_eq!(chunks_for_range(10, CS, 10, 5).unwrap(), 0..0);
    assert_eq!(chunks_for_range(10, CS, 0, 100).unwrap(), 0..1);
    assert_eq!(chunks_for_range(3 * cs, CS, cs - 1, 2).unwrap(), 0..2);
    assert_eq!(chunks_for_range(3 * cs, CS, cs, cs).unwrap(), 1..2);
    assert_eq!(chunks_for_range(3 * cs, CS, cs, cs + 1).unwrap(), 1..3);
    assert_eq!(chunks_for_range(3 * cs + 1, CS, 0, u64::MAX).unwrap(), 0..4);
    assert_eq!(
        chunks_for_range(u64::MAX, CS, u64::MAX - 1, u64::MAX)
            .unwrap()
            .end,
        u64::MAX.div_ceil(cs)
    );
    assert_eq!(blob::chunk_count(0, CS).unwrap(), 0);
    assert_eq!(blob::chunk_count(1, CS).unwrap(), 1);
    assert_eq!(blob::chunk_count(cs, CS).unwrap(), 1);
    assert_eq!(blob::chunk_count(cs + 1, CS).unwrap(), 2);
    assert_eq!(chunk_len(cs + 1, CS, 1).unwrap(), 1);
    assert!(chunk_len(0, CS, 0).is_err());
    assert_eq!(blob::chunk_byte_range(cs + 1, CS, 1).unwrap(), cs..cs + 1);
    assert!(blob::chunk_count(10, 65_535).is_err());
    assert!(blob::chunk_count(10, ssync_format::blob::MAX_CHUNK_SIZE + 1).is_err());
    assert!(blob::chunk_count(10, 8_388_608).is_ok());
    assert!(chunks_for_range(10, 1, 0, 1).is_err());
}

// ---------- thumbnails ----------

#[test]
fn thumb_round_trip_and_tamper() {
    let jpeg = b"\xff\xd8 fake jpeg \xff\xd9".to_vec();
    let sealed = seal_thumb(&fk(), &jpeg).unwrap();
    assert_eq!(open_thumb(&fk(), &sealed).unwrap(), jpeg);
    flip_each_byte(&sealed, |t| assert!(open_thumb(&fk(), t).is_err()));
    for n in [0, 24, 25, 40, sealed.len() - 1] {
        assert!(open_thumb(&fk(), &sealed[..n]).is_err());
    }
    assert!(open_thumb(&FileKey::from_bytes(&[0; 32]), &sealed).is_err());
    // A chunk is not a thumbnail.
    let chunk = seal_chunk(&fk(), 0, jpeg.len() as u64, CS, &jpeg).unwrap();
    assert_eq!(
        open_thumb(&fk(), &chunk).unwrap_err(),
        Error::Authentication
    );
    assert!(seal_thumb(&fk(), &vec![0; blob::MAX_THUMB_BYTES + 1]).is_err());
    assert!(seal_thumb(&fk(), &vec![0; blob::MAX_THUMB_BYTES]).is_ok());
}

// ---------- records ----------

fn sample_record() -> LogRecord {
    LogRecord {
        device_id: vec![9; 16],
        device_counter: 1,
        created_at_ms: 123,
        device_name: "dev".into(),
        ops: vec![
            Op::put(PutNode {
                id: vec![1; 16],
                parent_id: vec![0; 16],
                name: "a.jpg".into(),
                kind: NodeKind::File as i32,
                mtime_ms: 5,
                base_seq: 0,
                file: Some(FileInfo {
                    format_version: 0,
                    key_slots: Vec::new(),
                    chunk_key_slots: Vec::new(),
                    size: 1,
                    content_hash: vec![2; 32],
                    file_key: vec![3; 32],
                    chunk_size: CS,
                    chunk_ids: vec![4; 32],
                    thumb: None,
                    media: None,
                 chunk_lengths: Vec::new() }),
            }),
            Op::remove([1; 16], 3),
        ],
    }
}

#[test]
fn record_round_trip_and_tamper() {
    let mk = ssync_format::MasterKey::from_bytes(&[5; 32]);
    let key = mk.log_key();
    let vault = [0xaa; 16];
    let rid = [0xbb; 16];
    let rec = sample_record();
    let sealed = seal_record(&key, &vault, &rid, &rec).unwrap();
    assert_eq!(open_record(&key, &vault, &rid, &sealed).unwrap(), rec);
    flip_each_byte(&sealed, |t| {
        let err = open_record(&key, &vault, &rid, t).unwrap_err();
        assert!(err.is_corruption(), "{err:?}");
    });
    let mut other = vault;
    other[3] ^= 1;
    assert_eq!(
        open_record(&key, &other, &rid, &sealed).unwrap_err(),
        Error::Authentication
    );
    let mut other = rid;
    other[15] ^= 1;
    assert_eq!(
        open_record(&key, &vault, &other, &sealed).unwrap_err(),
        Error::Authentication
    );
    let wrong = ssync_format::MasterKey::from_bytes(&[6; 32]).log_key();
    assert_eq!(
        open_record(&wrong, &vault, &rid, &sealed).unwrap_err(),
        Error::Authentication
    );
    for n in [0, 1, 24, 25, 40, sealed.len() - 1] {
        assert!(open_record(&key, &vault, &rid, &sealed[..n]).is_err());
    }
    let mut v0 = sealed.clone();
    v0[0] = 0;
    assert_eq!(
        open_record(&key, &vault, &rid, &v0).unwrap_err(),
        Error::Invalid("v1 envelope")
    );
    // The log key is derived from the master key, not the master key itself.
    assert_ne!(key.as_bytes(), mk.as_bytes());
}

#[test]
fn record_limits_and_file_info_debug() {
    let key = ssync_format::MasterKey::from_bytes(&[5; 32]).log_key();
    let mut rec = sample_record();
    rec.ops = (1u128..=1001)
        .map(|n| Op::remove(n.to_be_bytes(), 1))
        .collect();
    assert!(seal_record(&key, &[0; 16], &[1; 16], &rec).is_err());
    rec.ops.truncate(1000);
    assert!(seal_record(&key, &[0; 16], &[1; 16], &rec).is_ok());
    let rec = sample_record();
    let Some(ssync_format::record::op::Kind::Put(p)) = &rec.ops[0].kind else {
        panic!()
    };
    let file = p.file.as_ref().unwrap();
    let dbg = format!("{file:?}");
    assert!(dbg.contains("REDACTED") && !dbg.contains("[3, 3"), "{dbg}");
    assert_eq!(file.file_key().unwrap().as_bytes(), &[3; 32]);
    assert_eq!(file.chunk_id(0), Some([4; 32]));
    assert_eq!(file.chunk_id(1), None);
}

#[test]
fn authenticated_garbage_is_decode_error_and_unknown_fields_are_ignored() {
    use prost::Message;
    // Unknown field 99 (varint) is ignored on decode.
    let mut bytes = sample_record().encode_to_vec();
    bytes.extend_from_slice(&[0x98, 0x06, 0x01]);
    assert_eq!(
        LogRecord::decode(bytes.as_slice()).unwrap(),
        sample_record()
    );
    // Field numbers on the wire match the .proto in FORMAT.md.
    let rec = LogRecord {
        device_id: vec![1],
        device_counter: 2,
        created_at_ms: 3,
        device_name: "d".into(),
        ops: vec![],
    };
    assert_eq!(
        rec.encode_to_vec(),
        vec![0x0a, 1, 1, 0x10, 2, 0x18, 3, 0x22, 1, b'd']
    );
    let op = Op::remove([7; 16], 5);
    let enc = op.encode_to_vec();
    assert_eq!(enc[0], 0x12); // field 2, length-delimited
    assert_eq!(&enc[2..4], &[0x0a, 16]);
    assert_eq!(&enc[enc.len() - 2..], &[0x10, 5]);
}

#[test]
fn local_key_is_the_documented_derivation_and_differs_from_the_log_key() {
    let mk = ssync_format::MasterKey::from_bytes(&[5; 32]);
    assert_eq!(
        mk.local_key().as_bytes(),
        &blake3::derive_key("sSync v1 local store key", &[5; 32])
    );
    assert_ne!(mk.local_key().as_bytes(), mk.log_key().as_bytes());
    assert_ne!(mk.local_key().as_bytes(), mk.as_bytes());
    assert_eq!(format!("{:?}", mk.local_key()), "LocalKey([REDACTED])");
}
