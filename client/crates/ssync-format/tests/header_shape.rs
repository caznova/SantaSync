//! FORMAT section 3 requires UTF-8 JSON objects with named fields at each level.
use serde_json::{Value, json};
use ssync_format::{Error, VaultHeader};

fn fixture() -> Value {
    let v: Value = serde_json::from_str(include_str!("vectors.json")).unwrap();
    v["header"].clone()
}

// Main's wire encoding of the known-answer header in vectors.json (not a Value:
// we want to notice changes in field order, number spelling, or whitespace).
const CANONICAL: &str = concat!(
    r#"{"format":"ssync-vault","version":1,"vault_id":"7661756c742d69642d30313233343536","#,
    r#""kdf":{"alg":"argon2id","version":19,"m_kib":16384,"t":1,"p":1,"salt":"303132333435363738393a3b3c3d3e3f"},"#,
    r#""wrap_password":{"nonce":"505152535455565758595a5b5c5d5e5f6061626364656667","#,
    r#""ct":"c2e180cde91a5a7204b4538e53f4c2b134f92b32df63b75dba5abaf5689c668e2d79ba9eb3312780859b3c89323693d0"},"#,
    r#""wrap_recovery":{"nonce":"606162636465666768696a6b6c6d6e6f7071727374757677","#,
    r#""ct":"8226232b7a02f03bd23c5a618badd34281cad92328dc13f341f36624480be762fd197252673a76bc278cc03b39410b03"},"#,
    r#""check":"a9d4a8dbf3bf5bb6346489c41d503f059e41cdfa9c3b783175e5c737b20386c8"}"#,
);

#[test]
fn canonical_header_is_a_fixed_point() {
    let reordered = serde_json::to_string_pretty(&fixture()).unwrap();
    assert_ne!(reordered, CANONICAL);
    for input in [reordered.as_str(), CANONICAL] {
        let header = VaultHeader::from_json(input.as_bytes()).unwrap();
        assert_eq!(header.to_json().unwrap(), CANONICAL.as_bytes());
    }
}

#[test]
fn one_edit_of_a_valid_header_is_rejected() {
    for (before, after) in [
        // Extra, duplicate, missing: outer object, KDF, and both wraps.
        (r#"{"format":"#, r#"{"x":1,"format":"#),
        (r#""kdf":{"#, r#""kdf":{"x":1,"#),
        (r#""wrap_password":{"#, r#""wrap_password":{"x":1,"#),
        (r#""wrap_recovery":{"#, r#""wrap_recovery":{"x":1,"#),
        (r#""version":1,"#, r#""version":1,"version":1,"#),
        (r#""p":1,"#, r#""p":1,"p":1,"#),
        (
            r#""wrap_password":{"#,
            r#""wrap_password":{"nonce":"505152535455565758595a5b5c5d5e5f6061626364656667","#,
        ),
        (
            r#""wrap_recovery":{"#,
            r#""wrap_recovery":{"nonce":"606162636465666768696a6b6c6d6e6f7071727374757677","#,
        ),
        (r#""version":1,"#, ""),
        (r#""p":1,"#, ""),
        (
            r#""nonce":"505152535455565758595a5b5c5d5e5f6061626364656667","#,
            "",
        ),
        (
            r#""nonce":"606162636465666768696a6b6c6d6e6f7071727374757677","#,
            "",
        ),
        (r#""version":1,"#, r#""version":1.0,"#),
        (r#""t":1,"#, r#""t":1e0,"#),
        (r#""p":1,"#, r#""p":-0,"#),
        // Uppercase and wrong hex length at every level.
        ("7661756c", "7661756C"),
        ("7661756c", "61756c"),
        ("3c3d3e3f", "3C3d3e3f"),
        ("3c3d3e3f", "3d3e3f"),
        ("c2e180cd", "C2e180cd"),
        ("c2e180cd", "e180cd"),
        ("6c6d6e6f", "6C6d6e6f"),
        ("6c6d6e6f", "6d6e6f"),
    ] {
        assert_eq!(
            CANONICAL.matches(before).count(),
            1,
            "ambiguous edit: {before}"
        );
        assert!(
            rejects(CANONICAL.replace(before, after).as_bytes()),
            "{before} -> {after}"
        );
    }
    let mut recovery_array = fixture();
    let w = &recovery_array["wrap_recovery"];
    recovery_array["wrap_recovery"] = json!([w["nonce"], w["ct"]]);
    assert!(rejects(&serde_json::to_vec(&recovery_array).unwrap()));
    assert!(rejects(format!("{CANONICAL} {{}}").as_bytes()));
    let mut padded = CANONICAL.as_bytes().to_vec();
    padded.resize(4096, b' ');
    assert!(VaultHeader::from_json(&padded).is_ok());
    padded.push(b' ');
    assert!(rejects(&padded));
    let mut invalid_utf8 = CANONICAL.as_bytes().to_vec();
    invalid_utf8[CANONICAL.find("ssync-vault").unwrap()] = 0xff;
    assert!(rejects(&invalid_utf8));
}

fn rejects(bytes: &[u8]) -> bool {
    matches!(VaultHeader::from_json(bytes), Err(Error::InvalidHeader))
}

#[test]
fn header_and_subobjects_require_member_names() {
    let h = fixture();
    let mut positional_kdf = h.clone();
    let k = &h["kdf"];
    positional_kdf["kdf"] = json!([
        k["alg"],
        k["version"],
        k["m_kib"],
        k["t"],
        k["p"],
        k["salt"]
    ]);
    let mut positional_wrap = h.clone();
    let w = &h["wrap_password"];
    positional_wrap["wrap_password"] = json!([w["nonce"], w["ct"]]);
    let positional_header = json!([
        h["format"],
        h["version"],
        h["vault_id"],
        h["kdf"],
        h["wrap_password"],
        h["wrap_recovery"],
        h["check"]
    ]);
    let rejected = [positional_header, positional_kdf, positional_wrap]
        .map(|v| rejects(&serde_json::to_vec(&v).unwrap()));
    assert_eq!(rejected, [true; 3], "header, kdf, wrap respectively");
}

#[test]
fn header_requires_utf8_even_in_unused_members() {
    let mut h = fixture();
    h["extra"] = json!("~");
    let mut bytes = serde_json::to_vec(&h).unwrap();
    let i = bytes.iter().position(|&b| b == b'~').unwrap();
    bytes[i] = 0xff;
    assert!(std::str::from_utf8(&bytes).is_err());
    assert!(rejects(&bytes), "non-UTF-8 header accepted");
}

#[test]
fn duplicate_recognized_members_are_not_last_wins() {
    // Test bytes, not a serde_json::Value that would already have merged the keys.
    let good = serde_json::to_string(&fixture()).unwrap();
    for (key, extra) in [
        ("format", json!("ssync-vault")),
        ("m_kib", json!(65536)),
        ("ct", json!("55".repeat(48))),
    ] {
        let key = format!("\"{key}\":");
        let duplicated = good.replacen(&key, &format!("{key}{extra},{key}"), 1);
        assert_ne!(duplicated, good);
        assert!(rejects(duplicated.as_bytes()));
    }
}
