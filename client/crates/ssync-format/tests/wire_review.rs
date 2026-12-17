//! Conformance checks using the committed header and independent expectations.
use proptest::prelude::*;
use ssync_format::{
    Error, FileKey, LogKey, MasterKey, VaultHeader, open_chunk, open_record, open_thumb,
};
use std::fmt::Write;
use std::sync::LazyLock;

static WIRE: LazyLock<String> = LazyLock::new(|| {
    let v: serde_json::Value = serde_json::from_str(include_str!("vectors.json")).unwrap();
    v["header"].to_string()
});

#[test]
fn header_token_boundaries_and_spelling() {
    let value: serde_json::Value = serde_json::from_str(&WIRE).unwrap();
    let duplicate = format!(r#""\u006bdf":{},"kdf":"#, value["kdf"]);
    let mut cases = vec![
        format!("\u{feff}{}", *WIRE),
        format!("{}\0", *WIRE),
        format!("{}x", *WIRE),
        WIRE.replace("\"kdf\":", &duplicate),
        WIRE.replace("\"t\":1", r#""\u0074":1,"t":1"#),
        WIRE.replace("\"argon2id\"", r#""argon2id\u0000""#),
        WIRE.replace("ssync-vault", r#"ssync-vault\uD83D\uDCF7"#),
        WIRE.replace("ssync-vault", r#"\uD800"#),
        WIRE.replace("ssync-vault", r#"\uDC00"#),
        WIRE.replace(
            "\"argon2id\"",
            &format!("{}0{}", "[".repeat(1200), "]".repeat(1200)),
        ),
    ];
    for spelling in ["1.0", "1e0", "-0", "01", "4294967296", "\"1\""] {
        cases.push(WIRE.replace("\"p\":1", &format!("\"p\":{spelling}")));
    }
    for invalid in cases {
        assert_ne!(invalid, *WIRE);
        assert!(invalid.len() < 4096);
        assert!(matches!(
            VaultHeader::from_json(invalid.as_bytes()),
            Err(Error::InvalidHeader)
        ));
    }
}

proptest! {
    #[test]
    fn different_spellings_verify_as_the_same_header(esc in any::<[u8; 32]>(), whitespace in 0..4usize) {
        let mut spelled = String::new();
        let mut inside = false;
        for (i, byte) in WIRE.bytes().enumerate() {
            if byte == b'"' { inside = !inside; spelled.push('"'); }
            else if inside && esc[i % 32] & (1 << (i / 32 % 8)) != 0 {
                write!(spelled, "\\u{byte:04x}").unwrap();
            } else {
                spelled.push(char::from(byte));
                if !inside && matches!(byte, b',' | b':') { spelled.push([' ', '\r', '\t', '\n'][whitespace]); }
            }
        }
        prop_assert!(spelled.len() <= 4096);
        let parsed = VaultHeader::from_json(spelled.as_bytes()).unwrap();
        let master = MasterKey::from_bytes(&std::array::from_fn(|i| 0x10 + i as u8));
        prop_assert_eq!(parsed.verify_with_master_key(&master, b"vault-id-0123456"), Ok(()));
        let canon = parsed.to_json().unwrap();
        prop_assert_eq!(VaultHeader::from_json(&canon).unwrap().to_json().unwrap(), &canon[..]);
        let canon_as_value: serde_json::Value = serde_json::from_slice(&canon).unwrap();
        prop_assert_eq!(canon_as_value.to_string(), WIRE.as_str());
    }

    #[test]
    fn large_file_ranges_match_wide_arithmetic(size in any::<u64>(), offset in any::<u64>(),
        len in any::<u64>(), cs in 65_536u32..=8_388_608) {
        let c = u128::from(cs);
        let end = (u128::from(offset) + u128::from(len)).min(u128::from(size));
        let range = if end == 0 || end <= u128::from(offset) { 0..0 } else {
            offset / u64::from(cs)..(1 + (end - 1) / c) as u64
        };
        prop_assert_eq!(ssync_format::chunks_for_range(size, cs, offset, len).unwrap(), range);
        if size > 0 {
            let last = (size - 1) / u64::from(cs);
            let start = (u128::from(last) * c) as u64;
            prop_assert_eq!(ssync_format::chunk_byte_range(size, cs, last).unwrap(), start..size);
            prop_assert_eq!(ssync_format::chunk_len(size, cs, last).unwrap() as u64, size - start);
        }
    }

    #[test]
    fn authenticated_extension_does_not_change_the_record(unknown in prop::collection::vec(any::<u8>(), 0..512),
        counter in any::<u64>(), nonce in any::<[u8; 24]>()) {
        use chacha20poly1305::{KeyInit, XChaCha20Poly1305, aead::{Aead, Payload}};
        use prost::Message;
        let record = ssync_format::LogRecord {
            device_id: vec![1;16], device_counter: counter, ops: vec![ssync_format::Op::remove([7;16], 3)],
            ..Default::default()
        };
        let mut plain = record.encode_to_vec();
        prost::encoding::bytes::encode(23, &unknown, &mut plain);
        let key = [4; 32];
        let aad = [b"sSync v1 log record".as_slice(), &[1;16], &[2;16]].concat();
        let mut frame = vec![1];
        frame.extend_from_slice(&nonce);
        frame.extend(XChaCha20Poly1305::new((&key).into()).encrypt((&nonce).into(), Payload { msg: &plain, aad: &aad }).unwrap());
        prop_assert_eq!(open_record(&LogKey::from_bytes(&key), &[1;16], &[2;16], &frame).unwrap(), record);
    }

    #[test]
    fn bounded_noise_does_not_open(bytes in prop::collection::vec(any::<u8>(), 0..512),
        key in any::<[u8; 32]>(), version_one in any::<bool>()) {
        let mut wire = bytes;
        if version_one && !wire.is_empty() { wire[0] = 1; }
        prop_assert!(VaultHeader::from_json(&wire).is_err()); // valid v1 header cannot fit
        let fk = FileKey::from_bytes(&key);
        let size = wire.len().saturating_sub(41) as u64;
        prop_assert!(open_chunk(&fk, 0, size, 65_536, &wire).is_err());
        prop_assert!(open_thumb(&fk, &wire).is_err());
        prop_assert!(open_record(&LogKey::from_bytes(&key), &[0;16], &[1;16], &wire).is_err());
    }
}
