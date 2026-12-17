use ssync_format::VaultHeader;

// Public fixture. Generated without ssync-format: Go x/crypto v0.54.0
// argon2.IDKey(NFC(password), salt, 2, 16403, 3, 32), then NewX.Seal
// for each wrap; BLAKE3 portable C 1.8.7 for recovery KEK/header MAC.
// 16403 is not a multiple of 4*p: the declared (not rounded) cost goes
// in Argon2's initial hash and the sSync check.
const HEADER: &[u8] = br#"{
  "format":"ssync-vault","version":1,"vault_id":"7661756c742d69642d30313233343536",
  "kdf":{"alg":"argon2id","version":19,"m_kib":16403,"t":2,"p":3,"salt":"303132333435363738393a3b3c3d3e3f"},
  "wrap_password":{"nonce":"505152535455565758595a5b5c5d5e5f6061626364656667","ct":"cd6698d64f5a7d1237160e77b21790f183c820554890ab55bd6516ba8c79d49b934a6d000beb4c9a42f0444f2b333056"},
  "wrap_recovery":{"nonce":"606162636465666768696a6b6c6d6e6f7071727374757677","ct":"8226232b7a02f03bd23c5a618badd34281cad92328dc13f341f36624480be762fd197252673a76bc278cc03b39410b03"},
  "check":"4b321d0910f334962fbaea23f8742ab9aff38cda80648175c3e4ff8235a23163"
}"#;

#[test]
fn opens_independently_derived_three_lane_password_wrap() {
    let header = VaultHeader::from_json(HEADER).unwrap();
    let master = header
        .open_with_password("password-Cafe\u{301}-\u{2603}")
        .unwrap();
    assert_eq!(master.as_bytes(), &std::array::from_fn(|i| 0x10 + i as u8));
}
