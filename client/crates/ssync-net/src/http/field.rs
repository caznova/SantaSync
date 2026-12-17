//! HTTP token and quoted-string syntax (RFC 9110 sections 5.6 and 8.3).

fn token(input: &[u8]) -> (&[u8], &[u8]) {
    let end = input
        .iter()
        .position(|&b| !b.is_ascii_alphanumeric() && !b"!#$%&'*+-.^_`|~".contains(&b))
        .unwrap_or(input.len());
    input.split_at(end)
}

fn ows(input: &[u8]) -> &[u8] {
    &input[input
        .iter()
        .take_while(|&&b| matches!(b, b' ' | b'\t'))
        .count()..]
}

fn value(input: &[u8]) -> Option<&[u8]> {
    if let Some(mut tail) = input.strip_prefix(b"\"") {
        while let Some((&b, rest)) = tail.split_first() {
            tail = rest;
            match b {
                b'"' => return Some(tail),
                b'\\' => {
                    let (&escaped, rest) = tail.split_first()?;
                    if !quoted_byte(escaped) {
                        return None;
                    }
                    tail = rest;
                }
                _ if !quoted_byte(b) => return None,
                _ => (),
            }
        }
        None
    } else {
        let (word, rest) = token(input);
        (!word.is_empty()).then_some(rest)
    }
}

fn quoted_byte(b: u8) -> bool {
    b == b'\t' || (b >= b' ' && b != 0x7f)
}

/// RFC 9112 chunk-size and optional chunk extensions (not trailer fields).
pub(super) fn chunk_size(input: &[u8]) -> Option<u64> {
    let n = input.iter().take_while(|b| b.is_ascii_hexdigit()).count();
    let size = u64::from_str_radix(std::str::from_utf8(&input[..n]).ok()?, 16).ok()?;
    let mut rest = &input[n..];
    while !rest.is_empty() {
        let after = ows(rest).strip_prefix(b";")?;
        let (name, after) = token(ows(after));
        if name.is_empty() {
            return None;
        }
        rest = if let Some(v) = ows(after).strip_prefix(b"=") {
            value(ows(v))?
        } else {
            after
        };
    }
    Some(size)
}

pub(super) fn media_type(input: &[u8], expected: &str) -> bool {
    let n = expected.len();
    if !input
        .get(..n)
        .is_some_and(|s| s.eq_ignore_ascii_case(expected.as_bytes()))
    {
        return false;
    }
    let mut rest = ows(&input[n..]);
    while !rest.is_empty() {
        let Some(after) = rest.strip_prefix(b";") else {
            return false;
        };
        rest = ows(after);
        // RFC 9110 parameters = *( OWS ";" OWS [ parameter ] ).
        if rest.is_empty() || rest.starts_with(b";") {
            continue;
        }
        let (name, after) = token(rest);
        let Some(after) = after.strip_prefix(b"=").and_then(value) else {
            return false;
        };
        if name.is_empty() {
            return false;
        }
        rest = ows(after);
    }
    true
}
