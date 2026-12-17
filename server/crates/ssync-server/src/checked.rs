//! Shared primitives for the managed store's durable checked text files
//! (reservation records, sweep manifests and receipts, vault log entries,
//! pin and restore roots).
//!
//! Every managed sidecar file is one canonical text body with a trailing
//! `digest <64 lowercase hex>` line whose BLAKE3 value covers every
//! preceding byte, newline included. Parsers refuse anything whose
//! canonical re-encode is not byte-identical to what was read, so a torn,
//! altered or foreign file fails closed. The helpers here are the exact
//! encoder and parser rules; each owning module defines its own record
//! grammar on top.

#![forbid(unsafe_code)]

/// Append the trailing BLAKE3 digest line over every preceding byte.
pub(crate) fn encode_checked(mut body: Vec<u8>) -> Vec<u8> {
    let digest = blake3::hash(&body);
    body.extend_from_slice(b"digest ");
    body.extend_from_slice(hex::encode(digest.as_bytes()).as_bytes());
    body.push(b'\n');
    body
}

/// Split off and verify the trailing `digest` line of a checked text file:
/// the digest is BLAKE3 over every preceding byte, newline included, and
/// the file must end on a line. Returns the body lines without the digest
/// line. `what` names the file kind in corruption messages.
pub(crate) fn split_checked_lines<'a>(bytes: &'a [u8], what: &str) -> Result<Vec<&'a str>, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| format!("non-utf8 {what}"))?;
    if !text.ends_with('\n') {
        return Err(format!("{what} does not end on a line"));
    }
    let lines: Vec<&str> = text.lines().collect();
    let digest_line = lines.last().ok_or_else(|| format!("empty {what}"))?;
    let digest_hex = digest_line
        .strip_prefix("digest ")
        .ok_or_else(|| format!("missing {what} digest"))?;
    let digest_raw = hex::decode(digest_hex)
        .ok()
        .filter(|d| d.len() == 32)
        .ok_or_else(|| format!("malformed {what} digest"))?;
    // The digest covers every byte before the digest line, newline included.
    let body_len = bytes.len() - digest_line.len() - 1;
    let computed = blake3::hash(&bytes[..body_len]);
    if computed.as_bytes() != digest_raw.as_slice() {
        return Err(format!("{what} digest mismatch"));
    }
    Ok(lines[..lines.len() - 1].to_vec())
}

/// Strict decimal: non-empty ASCII digits only (no signs, no padding).
pub(crate) fn parse_u64(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// Exactly 64 lowercase hex characters decoded into 32 bytes.
pub(crate) fn parse_hex32(value: &str) -> Option<[u8; 32]> {
    let raw = hex::decode(value).ok()?;
    let mut out = [0u8; 32];
    if raw.len() != 32 {
        return None;
    }
    out.copy_from_slice(&raw);
    Some(out)
}

/// `<key> <value>` line splitter.
pub(crate) fn kv<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.strip_prefix(key)?.strip_prefix(' ')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err_of(result: Result<Vec<&str>, String>) -> String {
        match result {
            Ok(_) => panic!("expected failure"),
            Err(e) => e,
        }
    }

    #[test]
    fn checked_round_trip_and_digest_verification() {
        let bytes = encode_checked(b"ssync-test 1\nfield value\n".to_vec());
        let lines = split_checked_lines(&bytes, "test file").unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "ssync-test 1");
        assert_eq!(lines[1], "field value");

        // One flipped byte anywhere in the body is corruption.
        let mut tampered = bytes.clone();
        tampered[5] ^= 0x01;
        assert!(err_of(split_checked_lines(&tampered, "test file")).contains("digest mismatch"));

        // A tampered digest value is corruption, not a shorter body.
        let mut tampered_digest = bytes.clone();
        let last = tampered_digest.len() - 2; // inside the hex digits
        tampered_digest[last] = if tampered_digest[last] == b'0' {
            b'1'
        } else {
            b'0'
        };
        assert!(
            err_of(split_checked_lines(&tampered_digest, "test file")).contains("digest mismatch")
        );

        // A missing trailing newline never parses.
        let mut no_newline = bytes.clone();
        no_newline.pop();
        assert!(err_of(split_checked_lines(&no_newline, "test file")).contains("end on a line"));

        // Non-utf8 bodies are refused outright.
        let mut binary = bytes;
        binary[0] = 0xff;
        assert!(err_of(split_checked_lines(&binary, "test file")).contains("non-utf8"));
    }

    #[test]
    fn strict_scalars_and_kv() {
        assert!(parse_u64("0").is_some());
        assert!(parse_u64("18446744073709551615").is_some());
        assert!(parse_u64("").is_none());
        assert!(parse_u64("+1").is_none());
        assert!(parse_u64("-1").is_none());
        // Note: leading zeros parse (the canonical re-encode check in the
        // record grammars is what refuses non-canonical numbers).
        assert!(parse_u64("007").is_some());
        assert!(parse_u64(" 1").is_none());
        assert!(parse_u64("1x").is_none());

        let id = [7u8; 32];
        assert_eq!(parse_hex32(&hex::encode(id)), Some(id));
        assert!(parse_hex32(&hex::encode([7u8; 31])).is_none());
        assert!(parse_hex32("zz").is_none());

        assert_eq!(kv("target abcd", "target"), Some("abcd"));
        assert_eq!(kv("targets abcd", "target"), None);
        assert_eq!(kv("target", "target"), None);
    }
}
