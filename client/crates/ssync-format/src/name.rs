//! Node names (FORMAT.md §5.1).

use unicode_normalization::{UnicodeNormalization, is_nfc};

use crate::{Error, Result};

/// Longest name in bytes.
pub const MAX_NAME_BYTES: usize = 255;

/// True when `name` is 1..=255 bytes of NFC UTF-8, not `.` or `..`, without `/` or U+0000.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name != "."
        && name != ".."
        && !name.contains(['/', '\0'])
        && is_nfc(name)
}

/// NFC-normalizes `name` (what a writer does before writing) and validates the result.
pub fn normalize_name(name: &str) -> Result<String> {
    let nfc: String = name.nfc().collect();
    if is_valid_name(&nfc) {
        Ok(nfc)
    } else {
        Err(Error::Invalid("name"))
    }
}

/// Splits at the extension: the part from the last `.` when that `.` is not the first character.
pub(crate) fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    }
}

/// Longest prefix of `s` that is at most `max` bytes and ends at a character boundary.
pub(crate) fn truncate_at_char(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Name of a conflict copy: ` (conflict N)` inserted before the extension, stem shortened at a
/// character boundary so the result fits 255 bytes.
///
/// When the extension plus marker alone exceed 255 bytes, drop the stem and shorten
/// the extension from its end.
pub fn conflict_name(name: &str, old_seq: u64) -> String {
    let marker = format!(" (conflict {old_seq})");
    let (stem, ext) = split_extension(name);
    let (stem, ext) = if marker.len() + ext.len() <= MAX_NAME_BYTES {
        (
            truncate_at_char(stem, MAX_NAME_BYTES - marker.len() - ext.len()),
            ext,
        )
    } else {
        ("", truncate_at_char(ext, MAX_NAME_BYTES - marker.len()))
    };
    let out = format!("{stem}{marker}{ext}");
    debug_assert!(out.len() <= MAX_NAME_BYTES);
    out
}

/// Display name for the `rank`-th (0-based, ordered by `created_seq`) visible sibling with this
/// name: rank 0 keeps the name, rank 1 gets ` (2)`, rank 2 ` (3)` and so on, appended at the end.
pub fn display_name(name: &str, rank: usize) -> String {
    if rank == 0 {
        name.to_owned()
    } else {
        format!("{name} ({})", rank + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validity() {
        assert!(is_valid_name("a"));
        assert!(is_valid_name(".hidden"));
        assert!(is_valid_name("Ä.jpg"));
        assert!(!is_valid_name(""));
        assert!(!is_valid_name("."));
        assert!(!is_valid_name(".."));
        assert!(is_valid_name("..."));
        assert!(!is_valid_name("a/b"));
        assert!(!is_valid_name("a\0b"));
        assert!(!is_valid_name("A\u{308}")); // NFD
        assert!(is_valid_name(&"x".repeat(255)));
        assert!(!is_valid_name(&"x".repeat(256)));
        assert!(!is_valid_name(&"é".repeat(128))); // 256 bytes
        assert_eq!(normalize_name("A\u{308}.jpg").unwrap(), "\u{c4}.jpg");
        assert!(normalize_name("..").is_err());
    }

    #[test]
    fn conflict_names() {
        assert_eq!(conflict_name("photo.jpg", 7), "photo (conflict 7).jpg");
        assert_eq!(
            conflict_name("archive.tar.gz", 12),
            "archive.tar (conflict 12).gz"
        );
        assert_eq!(conflict_name(".bashrc", 3), ".bashrc (conflict 3)");
        assert_eq!(conflict_name("README", 3), "README (conflict 3)");
        assert_eq!(conflict_name("a.", 3), "a (conflict 3).");
        let long = format!("{}.jpg", "é".repeat(126)); // 252 + 4 bytes
        let c = conflict_name(&long, 99);
        assert!(c.len() <= 255 && is_valid_name(&c), "{c}");
        assert!(c.ends_with(" (conflict 99).jpg"));
        let huge_ext = format!("a.{}", "x".repeat(250));
        let c = conflict_name(&huge_ext, u64::MAX);
        assert!(c.len() <= 255 && is_valid_name(&c));
        assert!(c.starts_with(" (conflict 18446744073709551615)."));
        let ext = format!("a.{}end", "é".repeat(125));
        assert_eq!(
            conflict_name(&ext, 1),
            format!(" (conflict 1).{}", "é".repeat(120))
        );
    }

    #[test]
    fn display_names() {
        assert_eq!(display_name("a.jpg", 0), "a.jpg");
        assert_eq!(display_name("a.jpg", 1), "a.jpg (2)");
        assert_eq!(display_name("a.jpg", 2), "a.jpg (3)");
    }
}
