use super::jobs::TransferJob;
use crate::state::Credentials;
use anyhow::Result;
use ssync_format::{
    FileKey, blob_id,
    record::{FileInfo, Media, Thumb},
    seal_thumb,
};
use ssync_writer::WriterTransport;
use std::{
    fs::File,
    io::{Read, Seek},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub(super) fn mime(name: &str) -> &'static str {
    match Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "avif" => "image/avif",
        "dng" => "image/x-adobe-dng",
        "ico" => "image/x-icon",
        "tiff" | "tif" => "image/tiff",
        "bmp" => "image/bmp",
        "mov" => "video/quicktime",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "3gp" => "video/3gpp",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "ogg" | "oga" => "audio/ogg",
        "opus" => "audio/opus",
        "txt" | "md" => "text/plain",
        "csv" => "text/csv",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

pub(super) fn is_visual_media(name: &str) -> bool {
    let m = mime(name);
    m.starts_with("image/") || m.starts_with("video/")
}

fn collect_helper_stdout(
    mut child: Child,
    check: impl Fn() -> Result<()>,
) -> Option<Zeroizing<Vec<u8>>> {
    use rustix::fs::{OFlags, fcntl_setfl};
    let data = (|| {
        let mut pipe = child.stdout.take()?;
        fcntl_setfl(&pipe, OFlags::NONBLOCK).ok()?;
        let start = Instant::now();
        let mut buf = Zeroizing::new(Vec::new());
        let mut chunk = Zeroizing::new([0u8; 8192]);
        while start.elapsed() < Duration::from_secs(10) && check().is_ok() {
            match pipe.read(chunk.as_mut_slice()) {
                Ok(0) => return Some(buf),
                Ok(n) if buf.len() + n <= 2 << 20 => buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => break,
            }
        }
        None
    })();
    if data.is_none() {
        let _ = child.kill();
    }
    if !child.wait().ok()?.success() {
        return None;
    }
    data
}

// ImageIO is best-effort, memory-only, and runs outside the daemon with a time and memory budget.
fn thumbnail(
    file: &mut File,
    check: impl Fn() -> Result<()>,
) -> Option<(u32, u32, Zeroizing<Vec<u8>>)> {
    file.rewind().ok()?;
    let child = Command::new("/usr/sbin/taskpolicy")
        .args([
            "-m",
            "512",
            "/usr/bin/osascript",
            "-l",
            "JavaScript",
            "-e",
            include_str!("thumbnail.js"),
        ])
        .env_clear()
        .stdin(file.try_clone().ok()?)
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let data = collect_helper_stdout(child, check)?;
    let mut parts = std::str::from_utf8(&data).ok()?.split_ascii_whitespace();
    let w = parts.next()?.parse().ok()?;
    let h = parts.next()?.parse().ok()?;
    let jpeg = Zeroizing::new(
        data_encoding::BASE64
            .decode(parts.next()?.as_bytes())
            .ok()?,
    );
    Some((w, h, jpeg))
}

struct VideoPoster {
    video_width: u32,
    video_height: u32,
    thumb_width: u32,
    thumb_height: u32,
    duration_ms: u64,
    jpeg: Zeroizing<Vec<u8>>,
}

fn video_thumb_helper() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("ssync-video-thumb");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    #[cfg(test)]
    {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        for rel in [
            "../SsyncMacApp/.build/debug/ssync-video-thumb",
            "../SsyncMacApp/.build/release/ssync-video-thumb",
            "../build/SsyncMac.app/Contents/MacOS/ssync-video-thumb",
        ] {
            let candidate = manifest.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

// AVFoundation poster extraction runs in a separate memory-capped helper process with cleared env.
fn video_thumbnail(path: &Path, check: impl Fn() -> Result<()>) -> Option<VideoPoster> {
    let helper = video_thumb_helper()?;
    let child = Command::new("/usr/sbin/taskpolicy")
        .arg("-m")
        .arg("256")
        .arg(helper)
        .arg(path)
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let data = collect_helper_stdout(child, check)?;
    let mut parts = std::str::from_utf8(&data).ok()?.split_ascii_whitespace();
    let video_width = parts.next()?.parse().ok()?;
    let video_height = parts.next()?.parse().ok()?;
    let thumb_width = parts.next()?.parse().ok()?;
    let thumb_height = parts.next()?.parse().ok()?;
    let duration_ms = parts.next()?.parse().ok()?;
    let jpeg = Zeroizing::new(
        data_encoding::BASE64
            .decode(parts.next()?.as_bytes())
            .ok()?,
    );
    if jpeg.is_empty() {
        return None;
    }
    Some(VideoPoster {
        video_width,
        video_height,
        thumb_width,
        thumb_height,
        duration_ms,
        jpeg,
    })
}

pub(super) fn preview_for_enqueue(
    file: &mut File,
    path: &Path,
    name: &str,
) -> (u32, u32, u64, Option<Vec<u8>>) {
    let m = mime(name);
    if m.starts_with("image/")
        && let Some((_, _, jpeg)) = thumbnail(file, || Ok(()))
    {
        return (0, 0, 0, Some(jpeg.to_vec()));
    }
    if m.starts_with("video/")
        && let Some(v) = video_thumbnail(path, || Ok(()))
    {
        return (
            v.video_width,
            v.video_height,
            v.duration_ms,
            Some(v.jpeg.to_vec()),
        );
    }
    (0, 0, 0, None)
}

pub(super) fn attach(
    c: &Credentials,
    info: &mut FileInfo,
    f: &mut File,
    path: &Path,
    name: &str,
    thumbs: bool,
    job: &TransferJob,
) -> Result<()> {
    let mime = mime(name);
    let mut media_info = Media {
        mime: mime.into(),
        ..Default::default()
    };
    job.check()?;
    if thumbs {
        if mime.starts_with("image/")
            && let Some((width, height, jpeg)) = thumbnail(f, || job.check())
        {
            let key = FileKey::from_bytes(info.file_key.as_slice().try_into()?);
            let blob = seal_thumb(&key, &jpeg)?;
            let id = blob_id(&blob);
            job.check()?;
            c.remote.requests().put_blob(&id, &blob)?;
            info.thumb = Some(Thumb {
                blob_id: id.to_vec(),
                width,
                height,
            });
        } else if mime.starts_with("video/")
            && let Some(v) = video_thumbnail(path, || job.check())
        {
            media_info.width = v.video_width;
            media_info.height = v.video_height;
            media_info.duration_ms = v.duration_ms;
            let key = FileKey::from_bytes(info.file_key.as_slice().try_into()?);
            let blob = seal_thumb(&key, &v.jpeg)?;
            let id = blob_id(&blob);
            job.check()?;
            c.remote.requests().put_blob(&id, &blob)?;
            info.thumb = Some(Thumb {
                blob_id: id.to_vec(),
                width: v.thumb_width,
                height: v.thumb_height,
            });
        }
    }
    info.media = Some(media_info);
    Ok(())
}

impl super::Daemon {
    pub(super) fn durable_preview<'a>(
        &self,
        mime: &'a str,
        name: &str,
        path: &Path,
        open: impl FnOnce() -> Option<File>,
        valid: impl FnOnce(&File) -> bool,
    ) -> (&'a str, u32, u32, u64, Option<Vec<u8>>) {
        let visual =
            mime.starts_with("image/") || mime.starts_with("video/") || is_visual_media(name);
        let effective_mime = if mime.is_empty() && visual {
            self::mime(name)
        } else {
            mime
        };
        let preview = if visual && let Some(mut f) = open() {
            let preview = preview_for_enqueue(&mut f, path, name);
            valid(&f).then_some(preview)
        } else {
            None
        };
        let (w, h, duration, thumb) = preview.unwrap_or((0, 0, 0, None));
        (effective_mime, w, h, duration, thumb)
    }
}
