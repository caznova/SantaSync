//! Evidence, not prefix admission: hash under the ID, locator and type in
//! the candidate itself. Neither guard contents nor record semantics are a
//! filter. A search that runs out of fuel is never a negative finding.
use super::*;

pub(super) enum Search {
    Found,
    Complete,
    Unresolved,
}

struct Work {
    left: u64,
    progress: Option<std::time::Instant>,
}

impl Work {
    fn charge(&mut self, cost: usize) -> bool {
        if let Some(left) = self.left.checked_sub(cost as u64) {
            self.left = left;
            true
        } else {
            false
        }
    }

    fn progress(&mut self) {
        if let Some(t) = &mut self.progress
            && t.elapsed().as_secs() >= 5
        {
            diagnostic!("recover: counting checksum-valid frames after damage");
            *t = std::time::Instant::now();
        }
    }
}

#[derive(PartialEq, Eq)]
enum WindowStart {
    ScannedBoundary,
    Boundary,
    Interior,
}

/// Window starts are owned by [0, starts); remaining bytes are lookahead.
/// On start the declared envelope at 0, if complete, already failed its
/// checksum in the sequential scan. Charge it but don't hash it twice.
fn window(
    bytes: &[u8],
    pos: u64,
    starts: usize,
    start: WindowStart,
    work: &mut Work,
    mut visit: impl FnMut(u64, &Frame<'_>) -> io::Result<bool>,
) -> io::Result<Search> {
    // Account for the sequential scan's one failed digest *before* allowing
    // any other hashing, including an early return from the locator pass.
    let tried_at_zero = (start == WindowStart::ScannedBoundary)
        .then(|| layout(bytes.get(..PREFIX)?))
        .flatten()
        .filter(|&(_, len)| PREFIX + guard(len) + len + TAG <= bytes.len());
    if let Some((_, len)) = tried_at_zero
        && !work.charge(9 + len)
    {
        return Ok(Search::Unresolved);
    }
    // (a) A covered signature and length imply one (start, tag), even when
    // the frame moved and neither its mark nor its outer length survived.
    for at in memchr::memmem::find_iter(bytes, FRAMED) {
        let Some(word) = bytes.get(at..at + 8) else {
            continue;
        };
        let len = framed_length(word);
        if !(LOCATOR..=MAX_BODY).contains(&len) {
            continue;
        }
        let Some(i) = at.checked_sub(16 + PREFIX + guard(len)) else {
            continue;
        };
        if i >= starts {
            continue;
        }
        let b = at - 16;
        let Some(rest) = bytes.get(b..b + len + TAG) else {
            continue;
        };
        if i == 0 && tried_at_zero == Some((bytes[i + 8], len)) {
            continue;
        }
        work.progress();
        if !work.charge(9 + len) {
            return Ok(Search::Unresolved);
        }
        if let Some(f) = checked(bytes[i + 8], rest)
            && !visit(pos + i as u64, &f)?
        {
            return Ok(Search::Found);
        }
    }

    // (c) Only the first uncertified byte is a known frame boundary. In
    // ciphertext a length word alone is not evidence of an envelope start.
    let declared_at = |i: usize| {
        let prefix = &bytes[i..i + PREFIX];
        ((i == 0 && start != WindowStart::Interior) || prefix.starts_with(MARK))
            .then(|| layout(prefix))
            .flatten()
    };
    for i in 0..starts.min(bytes.len().saturating_sub(PREFIX - 1)) {
        let Some((typ, len)) = declared_at(i) else {
            continue;
        };
        let b = i + PREFIX + guard(len);
        let Some(rest) = bytes.get(b..b + len + TAG) else {
            continue;
        };
        let word = &rest[16..LOCATOR];
        if (i == 0 && tried_at_zero.is_some())
            || (word.starts_with(FRAMED) && framed_length(word) == len)
        {
            continue; // sequential scan or (a) checked this exact envelope
        }
        work.progress();
        if !work.charge(9 + len) {
            return Ok(Search::Unresolved);
        }
        if let Some(f) = checked(typ, rest)
            && !visit(pos + i as u64, &f)?
        {
            return Ok(Search::Found);
        }
    }

    // (b) An in-place classic locator gives the physical start; the distance
    // from there to the body gives exactly one guard size and <=256 lengths.
    // Reuse the incremental hash within that range. No same-ID exception:
    // displaced classic offsets do not locate their frame starts.
    for b in PREFIX..bytes.len().saturating_sub(LOCATOR + TAG - 1) {
        let body = &bytes[b..];
        let off = number(&body[16..]);
        let Some(i) = off.checked_sub(pos).and_then(|x| usize::try_from(x).ok()) else {
            continue;
        };
        let Some(pad) = (b - PREFIX).checked_sub(i) else {
            continue;
        };
        if i >= starts || pad > guard(MAX_BODY) {
            continue;
        }
        let lo = LOCATOR.max(256 * pad);
        let hi = MAX_BODY.min(256 * pad + 255).min(body.len() - TAG);
        let typ = bytes[i + 8];
        let declared = declared_at(i).map(|(_, len)| len);
        let mut lengths = (lo..=hi).filter(|&len| declared != Some(len)); // checked by (c)
        let Some(first) = lengths.next() else {
            continue;
        };
        work.progress();
        if !work.charge(9 + first) {
            return Ok(Search::Unresolved);
        }
        let id = body[..16].try_into().unwrap();
        let mut h = frame_hasher(&id, off, typ);
        h.update(&body[..first]);
        let mut hashed = first;
        for len in std::iter::once(first).chain(lengths) {
            if !work.charge(len - hashed) {
                return Ok(Search::Unresolved);
            }
            h.update(&body[hashed..len]);
            hashed = len;
            if h.finalize().as_bytes() == &body[len..len + TAG]
                && !visit(
                    off,
                    &Frame {
                        id,
                        off,
                        typ,
                        fields: &body[LOCATOR..len],
                    },
                )?
            {
                return Ok(Search::Found);
            }
        }
    }
    Ok(Search::Complete)
}

pub(super) fn tail(bytes: &[u8], pos: u64) -> io::Result<End> {
    let n = bytes.len() as u64;
    let mut work = Work {
        left: 64 * n,
        progress: None,
    };
    Ok(
        match window(
            bytes,
            pos,
            bytes.len(),
            WindowStart::ScannedBoundary,
            &mut work,
            |_, _| Ok(false),
        )? {
            Search::Found => End::Refuse("valid frame after damage"),
            Search::Unresolved => End::Refuse(UNRESOLVED),
            Search::Complete => End::Tail(n),
        },
    )
}

pub(super) fn candidates(
    file: &File,
    from: u64,
    size: u64,
    mut visit: impl FnMut(u64, &Frame<'_>) -> io::Result<bool>,
) -> io::Result<Search> {
    let n = size - from;
    // One allowance across all overlapping reads and all three passes.
    let mut work = Work {
        left: (512 << 20).min(n.saturating_mul(64)),
        progress: Some(std::time::Instant::now()),
    };
    let mut buf = vec![0; n.min((2 * MAX_FRAME) as u64) as usize];
    let mut pos = from;
    while size - pos >= (PREFIX + LOCATOR + TAG) as u64 {
        let n = (size - pos).min(buf.len() as u64) as usize;
        let starts = n.min(MAX_FRAME);
        if !work.charge(n) {
            return Ok(Search::Unresolved);
        }
        work.progress();
        file.read_exact_at(&mut buf[..n], pos)?;
        let start = if pos == from {
            WindowStart::Boundary
        } else {
            WindowStart::Interior
        };
        match window(&buf[..n], pos, starts, start, &mut work, &mut visit)? {
            Search::Complete => pos += starts as u64,
            other => return Ok(other),
        }
    }
    Ok(Search::Complete)
}
