//! Cheap metadata for ordinary unfragmented ISO video. This is not a demuxer: skip media
//! payloads entirely and accept only the layouts we understand. Anything else uses ffprobe.
use std::fs::File;

use crate::sys;

use ssync_format::record::Media;

const MAX_MOOV: usize = 512 * 1024;

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}
fn wide(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn movie(file: &File, size: u64) -> Option<Vec<u8>> {
    let mut pos = 0;
    for _ in 0..64 {
        let mut header = [0; 16];
        sys::read_exact_at(file, &mut header[..8], pos).ok()?;
        let mut len = u64::from(word(&header, 0)?);
        let mut header_len = 8;
        if len == 1 {
            sys::read_exact_at(file, &mut header[8..], pos.checked_add(8)?)
                .ok()?;
            len = wide(&header, 8)?;
            header_len = 16;
        }
        if len < header_len || len > size.checked_sub(pos)? {
            return None;
        }
        if &header[4..8] == b"moov" {
            let n = usize::try_from(len - header_len).ok()?;
            if n > MAX_MOOV {
                return None;
            }
            let mut bytes = vec![0; n];
            sys::read_exact_at(file, &mut bytes, pos + header_len).ok()?;
            return Some(bytes);
        }
        pos += len;
    }
    None
}

// Only 32-bit, explicitly sized child boxes in this fast path. No recursion or offsets
// supplied by the source. A missing/duplicate required box is not a usable header.
fn children<'a>(
    mut bytes: &'a [u8],
    mut visit: impl FnMut(&[u8], &'a [u8]) -> Option<()>,
) -> Option<()> {
    while !bytes.is_empty() {
        let len = word(bytes, 0)? as usize;
        visit(bytes.get(4..8)?, bytes.get(8..len)?)?;
        bytes = bytes.get(len..)?;
    }
    Some(())
}
fn child<'a>(bytes: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let mut found = None;
    children(bytes, |tag, body| {
        if tag == name && found.replace(body).is_some() {
            return None;
        }
        Some(())
    })?;
    found
}

// mvhd and mdhd are full boxes with the same clock fields. 0 creation time = unknown.
fn clock(header: &[u8]) -> Option<(u64, u32, u64)> {
    match header.first()? {
        0 => Some((
            word(header, 4)?.into(),
            word(header, 12)?,
            word(header, 16)?.into(),
        )),
        1 => Some((wide(header, 4)?, word(header, 20)?, wide(header, 24)?)),
        _ => None,
    }
}

pub(super) fn inspect(file: &File, size: u64, mime: &str) -> Option<Media> {
    let movie = movie(file, size)?;
    // Let the demuxer resolve tagged creation-time overrides rather than guessing precedence.
    if [b"creation_time".as_slice(), b"creationdate"]
        .iter()
        .any(|key| {
            movie
                .windows(key.len())
                .any(|w| w.eq_ignore_ascii_case(key))
        })
    {
        return None;
    }
    let (created, scale, duration) = clock(child(&movie, b"mvhd")?)?;
    if scale == 0 || matches!(duration, 0 | 0xffff_ffff | u64::MAX) {
        return None;
    }
    let mut video = None;
    children(&movie, |tag, body| {
        if tag == b"mvex" {
            return None;
        } // fragmented: mvhd may describe only an initial segment
        if tag == b"trak" {
            let media = child(body, b"mdia")?;
            if child(media, b"hdlr")?.get(8..12)? == b"vide"
                && video.replace((body, media)).is_some()
            {
                return None; // multiple video tracks: let ffprobe choose v:0
            }
        }
        Some(())
    })?;
    let (track, media) = video?;
    let stbl = child(child(media, b"minf")?, b"stbl")?;
    let desc = child(stbl, b"stsd")?;
    if word(desc, 4)? != 1 {
        return None;
    }
    let mut dims = None;
    children(desc.get(8..)?, |codec, entry| {
        if dims.is_some()
            || !matches!(
                codec,
                b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"mp4v" | b"av01" | b"vp09"
            )
        {
            return None;
        }
        dims = Some((
            u32::from(u16::from_be_bytes(entry.get(24..26)?.try_into().ok()?)),
            u32::from(u16::from_be_bytes(entry.get(26..28)?.try_into().ok()?)),
        ));
        Some(())
    })?;
    let (mut width, mut height) = dims?;
    let tkhd = child(track, b"tkhd")?;
    let matrix = match (tkhd.first()?, tkhd.len()) {
        (0, 84) => &tkhd[40..],
        (1, 96) => &tkhd[52..],
        _ => return None,
    };
    if width == 0
        || height == 0
        || word(matrix, 36)? != width << 16
        || word(matrix, 40)? != height << 16
    {
        return None;
    }
    // Handle unit quarter-turn display matrices; non-square pixels, perspective and other
    // unusual presentation transforms go to the general-purpose probe.
    if word(matrix, 8)? != 0 || word(matrix, 20)? != 0 || word(matrix, 32)? != 1 << 30 {
        return None;
    }
    match (
        word(matrix, 0)? as i32,
        word(matrix, 4)? as i32,
        word(matrix, 12)? as i32,
        word(matrix, 16)? as i32,
    ) {
        (65536, 0, 0, 65536) | (-65536, 0, 0, -65536) => (),
        (0, 65536, -65536, 0) | (0, -65536, 65536, 0) => std::mem::swap(&mut width, &mut height),
        _ => return None,
    }
    let (track_created, track_scale, track_duration) = clock(child(media, b"mdhd")?)?;
    // Edit lists and tracks on different timelines can require demuxer-specific duration
    // handling. Take the fast path only when the movie and video clocks actually agree.
    if track_scale == 0
        || u128::from(track_duration) * u128::from(scale)
            != u128::from(duration) * u128::from(track_scale)
    {
        return None;
    }
    let created = if track_created == 0 {
        created
    } else {
        track_created
    };
    let taken_at_ms = if created == 0 {
        0
    } else {
        // Some cameras record UNIX seconds instead of seconds since 1904. Leave ambiguous
        // early dates to ffprobe's legacy-file handling.
        i64::try_from(created.checked_sub(2_082_844_800)?.checked_mul(1000)?).ok()?
    };
    Some(Media {
        mime: mime.into(),
        width,
        height,
        taken_at_ms,
        duration_ms: duration
            .checked_mul(1000)?
            .checked_add(u64::from(scale) / 2)?
            / u64::from(scale),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn metadata_matches_ffprobe_including_rotated_track() {
        if ["ffmpeg", "ffprobe"]
            .iter()
            .any(|tool| Command::new(tool).arg("-version").output().is_err())
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rotated.mp4");
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=red:size=640x320:duration=1:rate=10",
                    "-threads",
                    "1",
                    "-c:v",
                    "mpeg4",
                    "-movflags",
                    "+faststart",
                    "-metadata",
                    "creation_time=2023-01-02T03:04:05Z"
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let mut bytes = std::fs::read(&path).unwrap();
        // Rotate the generated fixture's version-0 tkhd display matrix by 90 degrees.
        let body = bytes.windows(4).position(|w| w == b"tkhd").unwrap() + 4;
        assert_eq!(bytes[body], 0);
        let pos = body + 40;
        for (i, word) in [0i32, 65536, 0, -65536, 0, 0, 0, 0, 1 << 30]
            .into_iter()
            .enumerate()
        {
            bytes[pos + 4 * i..pos + 4 * i + 4].copy_from_slice(&word.to_be_bytes());
        }
        std::fs::write(&path, bytes).unwrap();
        let file = File::open(path).unwrap();
        let fast = inspect(&file, file.metadata().unwrap().len(), "video/mp4").unwrap();
        let general = super::super::external(
            &file,
            Some("video/mp4"),
            false,
            &super::super::DecodeBudget::new(),
        )
        .media
        .unwrap();
        assert_eq!((fast.width, fast.height), (320, 640));
        assert_eq!(fast, general);
    }

    #[test]
    fn malformed_lengths_and_duplicate_children_do_not_claim_metadata() {
        assert!(child(b"\0\0\0\0trak", b"trak").is_none());
        assert!(child(b"\xff\xff\xff\xfftrak", b"trak").is_none());
        assert!(child(b"\0\0\0\x08trak\0\0\0\x08trak", b"trak").is_none());
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, b"\0\0\0\x01moov\xff\xff\xff\xff\xff\xff\xff\xff")
            .unwrap();
        assert!(movie(&file, file.metadata().unwrap().len()).is_none());
    }
}
