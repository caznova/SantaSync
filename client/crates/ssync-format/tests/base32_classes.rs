use ssync_format::RecoveryKey;

#[test]
fn recovery_text_distinguishes_digits_separators_and_unused_bits() {
    // Zero is a public fixture. Inserting a byte tests the separator grammar;
    // replacing one tests the alphabet without tripping the length check.
    let compact = "A".repeat(52);
    let prefix = &compact[..51];
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    for b in 0..=127u8 {
        let c = char::from(b);
        let separator = b"- \t\r\n".contains(&b);
        assert_eq!(
            RecoveryKey::parse(&format!("{compact}{c}")).is_ok(),
            separator,
            "insert {b}"
        );
        let digit = alphabet.iter().position(|&d| d == b.to_ascii_uppercase());
        let first = RecoveryKey::parse(&format!("{c}{prefix}")).ok();
        assert_eq!(
            first.as_ref().map(|k| k.as_bytes()[0]),
            digit.map(|i| (i as u8) << 3),
            "first {b}"
        );
        // 51 digits account for 255 bits. Only bit 4 of the last digit
        // carries information; the other four must be zero (RFC 4648).
        let last = RecoveryKey::parse(&format!("{prefix}{c}")).ok();
        assert_eq!(
            last.as_ref().map(|k| k.as_bytes()[31]),
            digit.filter(|i| i % 16 == 0).map(|i| (i / 16) as u8),
            "last {b}"
        );
    }
}
