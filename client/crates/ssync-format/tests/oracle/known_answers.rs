//! Byte-for-byte interop with `generate.mjs`. All material here is public test data.
use super::Kdf;
use crate::{
    FileKey, LogRecord, MasterKey, RecoveryKey, VaultHeader, blob, crypto::FreshNonce,
    index::conflict_id, record,
};
use serde_json::Value;

fn answers() -> Value {
    serde_json::from_str(include_str!("answers.json")).unwrap()
}

fn seq<const N: usize>(start: u8) -> [u8; N] {
    std::array::from_fn(|i| start + i as u8)
}

const SALT: [u8; 16] = *b"sSync-v1-vectors";
const PW: &str = " p4 cafe\u{301} ";

#[test]
fn password_kdf_matches_reference_cli_at_two_three_and_four_lanes() {
    let v = answers();
    for p in 2..=4 {
        let kdf = Kdf {
            alg: "argon2id".into(),
            version: 19,
            m_kib: 16403,
            t: 2,
            p,
            salt: SALT,
        };
        assert_eq!(
            hex::encode(kdf.derive(PW).unwrap().as_slice()),
            v["password_keys"][p as usize - 2],
            "p={p}"
        );
    }
}

#[test]
fn independent_four_lane_header_opens_and_matches_both_wraps_and_check() {
    let v = answers();
    let header = VaultHeader::from_json(&serde_json::to_vec(&v["header"]).unwrap()).unwrap();
    let rk = RecoveryKey::from_bytes(&seq(32));
    let mk = header.open_with_password(PW).unwrap();
    assert_eq!(mk.as_bytes(), &seq(0));
    assert_eq!(
        header.open_with_recovery_key(&rk).unwrap().as_bytes(),
        mk.as_bytes()
    );
    let sealed = VaultHeader::create_fixed(
        PW,
        seq(96),
        SALT,
        (16403, 2, 4),
        &mk,
        &rk,
        [seq(128), seq(152)],
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&sealed.to_json().unwrap()).unwrap(),
        v["header"]
    );
}

#[test]
fn all_key_derivation_contexts_match() {
    let v = answers();
    let mk = MasterKey::from_bytes(&seq(0));
    let rk = RecoveryKey::from_bytes(&seq(32));
    assert_eq!(hex::encode(mk.log_key().as_bytes()), v["log_key"]);
    assert_eq!(hex::encode(mk.local_key().as_bytes()), v["local_key"]);
    assert_eq!(hex::encode(mk.header_key().as_slice()), v["header_key"]);
    assert_eq!(hex::encode(rk.kek().as_slice()), v["recovery_kek"]);
}

#[test]
fn recovery_text_matches_grouped_rfc4648() {
    let v = answers();
    let rk = RecoveryKey::from_bytes(&seq(32));
    let text = v["recovery_text"].as_str().unwrap();
    assert_eq!(rk.to_text().as_str(), text);
    assert_eq!(RecoveryKey::parse(text).unwrap().as_bytes(), rk.as_bytes());
}

#[test]
fn conflict_id_matches_hash_prefix() {
    assert_eq!(
        hex::encode(conflict_id(&seq(112), 0x0102_0304_0506_0708)),
        answers()["conflict_id"]
    );
}

#[test]
fn chunk_frame_and_hashes_match() {
    let v = answers();
    let fk = FileKey::from_bytes(&seq(64));
    let plain = [0xfe, 0xab, 0xcd];
    let index = 0x10203;
    let size = index * (4 << 20) + 3;
    let chunk = blob::seal_chunk_with(
        &fk,
        index,
        size,
        4 << 20,
        &plain,
        FreshNonce::fixed(seq(176)),
    )
    .unwrap();
    assert_eq!(hex::encode(&chunk), v["chunk"]);
    assert_eq!(hex::encode(blob::blob_id(&chunk)), v["chunk_id"]);
    assert_eq!(hex::encode(blob::content_hash(&plain)), v["content_hash"]);
}

#[test]
fn thumbnail_frame_matches() {
    let frame = blob::seal_thumb_with(
        &FileKey::from_bytes(&seq(64)),
        &[0xff, 0xd8, 0xff, 0xd9],
        FreshNonce::fixed(seq(200)),
    )
    .unwrap();
    assert_eq!(hex::encode(frame), answers()["thumb"]);
}

#[test]
fn record_frame_matches() {
    let log = MasterKey::from_bytes(&seq(0)).log_key();
    let r = LogRecord {
        device_id: seq::<16>(16).to_vec(),
        device_counter: 300,
        ..Default::default()
    };
    let frame =
        record::seal_record_with(&log, &seq(96), &seq(112), &r, FreshNonce::fixed(seq(224)))
            .unwrap();
    assert_eq!(hex::encode(frame), answers()["record"]);
}
