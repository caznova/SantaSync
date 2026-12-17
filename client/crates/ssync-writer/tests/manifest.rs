//! Offline integrity checks for the writer qualification manifests.
//!
//! These tests keep `crates/ssync-writer/evidence/writer-qual/SHA256SUMS`
//! (the historical `6d810a6d` qualifying-run manifest) distinct from
//! `SHA256SUMS.current-source` (current test-source integrity only) and
//! refuse stale digests, source tampering, log mixing, and self-referential
//! manifest entries.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

const HISTORICAL_RECOVERY_SHA256: &str =
    "65658a5a28a418f4ff19210eaa6c43e77ee3c1807202ed9c3421936f2ebdd4db";
const STALE_POST_LINT_RECOVERY_SHA256: &str =
    "433c26e07b111e4470c0c0ac30ccd9f1ab30043dbddddccb4f5916ca5b5fc922";

const EXPECTED_CURRENT_SOURCES: &[&str] = &[
    "../../tests/cases/encoding.rs",
    "../../tests/cases/recovery.rs",
    "../../tests/writer.rs",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct ManifestEntry {
    digest: String,
    rel_path: String,
}

fn writer_qual_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("evidence")
        .join("writer-qual")
}

/// Pure-Rust FIPS 180-4 SHA-256 (no external process or extra crate needed).
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

fn parse_manifest(contents: &str) -> Result<Vec<ManifestEntry>, String> {
    let mut entries = Vec::new();
    let mut seen_paths = BTreeSet::new();

    for (idx, line) in contents.lines().enumerate() {
        let line_no = idx + 1;
        if line.trim().is_empty() {
            return Err(format!("blank line at line {line_no}"));
        }
        let Some((digest, rel_path)) = line.split_once("  ") else {
            return Err(format!(
                "malformed manifest line {line_no}: expected '<64-hex>  <path>'"
            ));
        };
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(format!("invalid sha256 digest at line {line_no}: {digest}"));
        }
        if rel_path.is_empty() || Path::new(rel_path).is_absolute() {
            return Err(format!(
                "invalid relative path at line {line_no}: {rel_path}"
            ));
        }
        if !seen_paths.insert(rel_path.to_owned()) {
            return Err(format!("duplicate path at line {line_no}: {rel_path}"));
        }
        entries.push(ManifestEntry {
            digest: digest.to_owned(),
            rel_path: rel_path.to_owned(),
        });
    }

    if entries.is_empty() {
        return Err("manifest is empty".to_owned());
    }
    Ok(entries)
}

fn is_self_referential_or_manifest_path(rel_path: &str, manifest_name: &str) -> bool {
    let file_name = Path::new(rel_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    file_name == manifest_name || file_name.starts_with("SHA256SUMS")
}

fn verify_current_source_manifest(qual_dir: &Path, manifest_name: &str) -> Result<(), String> {
    let manifest_path = qual_dir.join(manifest_name);
    let contents = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("failed to read {}: {e}", manifest_path.display()))?;
    let entries = parse_manifest(&contents)?;

    let mut actual_paths = BTreeSet::new();
    for entry in &entries {
        if is_self_referential_or_manifest_path(&entry.rel_path, manifest_name) {
            return Err(format!(
                "refusing self-referential or manifest entry in {manifest_name}: {}",
                entry.rel_path
            ));
        }
        if entry.rel_path.ends_with(".log") || entry.rel_path == "EVIDENCE.md" {
            return Err(format!(
                "refusing historical qualification artifact in {manifest_name}: {}",
                entry.rel_path
            ));
        }
        if !entry.rel_path.starts_with("../../tests/") || !entry.rel_path.ends_with(".rs") {
            return Err(format!(
                "refusing non-test-source path in {manifest_name}: {}",
                entry.rel_path
            ));
        }
        // Reject tricky paths that escape ../../tests/ via extra '..' segments.
        let suffix = &entry.rel_path["../../tests/".len()..];
        if Path::new(suffix)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(format!(
                "refusing non-normalized path in {manifest_name}: {}",
                entry.rel_path
            ));
        }

        let target = qual_dir.join(&entry.rel_path);
        let actual = sha256_file(&target)?;
        if actual != entry.digest {
            return Err(format!(
                "checksum mismatch for {}: manifest={} actual={}",
                entry.rel_path, entry.digest, actual
            ));
        }
        actual_paths.insert(entry.rel_path.as_str());
    }

    let expected_paths: BTreeSet<&str> = EXPECTED_CURRENT_SOURCES.iter().copied().collect();
    if actual_paths != expected_paths {
        return Err(format!(
            "unexpected current-source manifest file set: expected={expected_paths:?} actual={actual_paths:?}"
        ));
    }

    Ok(())
}

#[test]
fn sha256_matches_nist_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn current_source_manifest_verifies_tracked_sources() {
    let qual_dir = writer_qual_dir();
    verify_current_source_manifest(&qual_dir, "SHA256SUMS.current-source")
        .expect("SHA256SUMS.current-source must match current writer test sources");
}

#[test]
fn historical_manifest_preserves_qualifying_logs_and_diverged_recovery_entry() {
    let qual_dir = writer_qual_dir();
    let contents =
        fs::read_to_string(qual_dir.join("SHA256SUMS")).expect("historical SHA256SUMS must exist");
    let entries = parse_manifest(&contents).expect("historical SHA256SUMS must parse");
    assert_eq!(
        entries.len(),
        12,
        "historical SHA256SUMS must retain all 12 entries"
    );

    let mut saw_recovery = false;
    let mut log_count = 0usize;
    for entry in &entries {
        assert!(
            !is_self_referential_or_manifest_path(&entry.rel_path, "SHA256SUMS"),
            "historical manifest must not be self-referential: {}",
            entry.rel_path
        );
        if entry.rel_path.ends_with(".log") {
            log_count += 1;
        }
        let actual = sha256_file(&qual_dir.join(&entry.rel_path))
            .expect("historical manifest target must exist on disk");
        if entry.rel_path == "../../tests/cases/recovery.rs" {
            saw_recovery = true;
            assert_eq!(
                entry.digest, HISTORICAL_RECOVERY_SHA256,
                "historical SHA256SUMS must preserve the 6d810a6d recovery.rs digest"
            );
            assert_ne!(
                actual, HISTORICAL_RECOVERY_SHA256,
                "current recovery.rs has diverged from 6d810a6d; historical manifest must remain distinct"
            );
        } else {
            assert_eq!(
                actual, entry.digest,
                "historical qualifying artifact {} must remain intact",
                entry.rel_path
            );
        }
    }
    assert!(
        saw_recovery,
        "historical SHA256SUMS must include recovery.rs"
    );
    assert_eq!(
        log_count, 8,
        "historical SHA256SUMS must cover all 8 qualifying logs"
    );
}

fn copy_current_source_fixture(tmp: &Path) -> PathBuf {
    let src_qual = writer_qual_dir();
    let dst_qual = tmp.join("evidence").join("writer-qual");
    fs::create_dir_all(&dst_qual).unwrap();
    fs::create_dir_all(tmp.join("tests").join("cases")).unwrap();

    fs::copy(
        src_qual.join("SHA256SUMS.current-source"),
        dst_qual.join("SHA256SUMS.current-source"),
    )
    .unwrap();
    for rel in EXPECTED_CURRENT_SOURCES {
        let src = src_qual.join(rel);
        let dst = dst_qual.join(rel);
        fs::copy(&src, &dst).unwrap();
    }
    dst_qual
}

#[test]
fn current_source_manifest_refuses_tampered_source_and_stale_digest() {
    let tmp = tempfile::tempdir().unwrap();
    let dst_qual = copy_current_source_fixture(tmp.path());

    // Baseline must verify before tampering.
    verify_current_source_manifest(&dst_qual, "SHA256SUMS.current-source")
        .expect("unmodified scratch copy must verify");

    // 1. Tamper with a single byte of recovery.rs -> must refuse.
    let recovery_path = dst_qual.join("../../tests/cases/recovery.rs");
    let original = fs::read(&recovery_path).unwrap();
    let mut tampered = original.clone();
    tampered.push(b'\n');
    fs::write(&recovery_path, &tampered).unwrap();

    let err = verify_current_source_manifest(&dst_qual, "SHA256SUMS.current-source")
        .expect_err("tampered recovery.rs must be refused");
    assert!(
        err.contains("checksum mismatch") && err.contains("recovery.rs"),
        "unexpected tamper error: {err}"
    );

    // Restore recovery.rs and inject the stale 30677bcd/52d26f00 digest -> must refuse.
    fs::write(&recovery_path, &original).unwrap();
    let manifest_path = dst_qual.join("SHA256SUMS.current-source");
    let current_manifest = fs::read_to_string(&manifest_path).unwrap();
    let stale_manifest = current_manifest
        .lines()
        .map(|line| {
            if line.ends_with("  ../../tests/cases/recovery.rs") {
                format!("{STALE_POST_LINT_RECOVERY_SHA256}  ../../tests/cases/recovery.rs")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(&manifest_path, stale_manifest).unwrap();

    let err = verify_current_source_manifest(&dst_qual, "SHA256SUMS.current-source")
        .expect_err("stale 30677bcd digest must be refused");
    assert!(
        err.contains("checksum mismatch") && err.contains(STALE_POST_LINT_RECOVERY_SHA256),
        "unexpected stale-digest error: {err}"
    );
}

#[test]
fn current_source_manifest_refuses_self_referential_and_log_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let dst_qual = copy_current_source_fixture(tmp.path());
    let manifest_path = dst_qual.join("SHA256SUMS.current-source");
    let base = fs::read_to_string(&manifest_path).unwrap();

    // 1. Self-referential entry referencing SHA256SUMS.current-source itself.
    let self_hash = sha256_hex(base.as_bytes());
    let with_self = format!("{base}{self_hash}  SHA256SUMS.current-source\n");
    fs::write(&manifest_path, with_self).unwrap();
    let err = verify_current_source_manifest(&dst_qual, "SHA256SUMS.current-source")
        .expect_err("self-referential manifest entry must be refused");
    assert!(
        err.contains("self-referential"),
        "unexpected self-referential error: {err}"
    );

    // 2. Historical log entry mixed into SHA256SUMS.current-source.
    let dummy_log = dst_qual.join("suite.log");
    fs::write(&dummy_log, b"historical log\n").unwrap();
    let log_hash = sha256_file(&dummy_log).unwrap();
    let with_log = format!("{base}{log_hash}  suite.log\n");
    fs::write(&manifest_path, with_log).unwrap();
    let err = verify_current_source_manifest(&dst_qual, "SHA256SUMS.current-source")
        .expect_err("historical log entry in current-source manifest must be refused");
    assert!(
        err.contains("historical qualification artifact"),
        "unexpected log-mixing error: {err}"
    );
}
