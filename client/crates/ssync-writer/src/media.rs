//! Best-effort metadata and previews. No optional decoder is on the commit-critical path.
mod mp4;

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

use chrono::DateTime;
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, codecs::jpeg::JpegEncoder,
    metadata::Orientation,
};
use serde_json::Value;
use ssync_format::{blob::MAX_THUMB_BYTES, record::Media};

use crate::budget::Budget;
use crate::sys;

pub(crate) struct DecodeBudget {
    encoded: Budget,
    pixels: Budget,
}
impl DecodeBudget {
    pub fn new() -> Self {
        // Called after scan and replay, before workers take any transient permits.
        #[cfg(not(windows))]
        let peak = {
            use nix::sys::resource::{UsageWho, getrusage};
            let peak = getrusage(UsageWho::RUSAGE_SELF)
                .ok()
                .and_then(|u| u64::try_from(u.max_rss()).ok());
            #[cfg(not(target_os = "macos"))]
            let peak = peak.and_then(|kib| kib.checked_mul(1024));
            peak
        };
        // ponytail: no peak-RSS probe on Windows; falls back to the same
        // "unknown peak" branch as a failed getrusage (no external codec budget).
        // Upgrade with GetProcessMemoryInfo in ssync-win32 when codecs matter.
        #[cfg(windows)]
        let peak: Option<u64> = None;
        // In addition to already-resident memory, leave room for encoded image
        // input (96 MiB), 32 maximal FileInfo results (125 MiB), shared chunk
        // windows + ciphertext/transport, record sealing and worker overhead.
        let available = match peak {
            Some(rss) => (1u64 << 30)
                .saturating_sub(rss)
                .saturating_sub(384 << 20)
                .max(64 << 20),
            None => 0,
        };
        Self {
            encoded: Budget::new(MAX_INPUT),
            pixels: Budget::new(available.min(MAX_PIXELS_BYTES)),
        }
    }

    fn with_codec<T>(&self, run: impl FnOnce(CodecLimit) -> T) -> Option<T> {
        let limit = CodecLimit(self.pixels.capacity());
        if limit.max_pixels() == 0 {
            return None;
        }
        let _permit = self.pixels.take(limit.0)?;
        Some(run(limit))
    }
}

const HEADER_BUDGET: u64 = 4 << 20;
const MAX_INPUT: u64 = 96 << 20;
const MAX_PIXELS_BYTES: u64 = 256 << 20;
// One external codec owns the same workspace used by builtin rasters. Allow
// 64 MiB for program/demux/filter state and 24 bytes per source pixel for the
// single-threaded first-frame path (frame buffers, conversion and output).
#[derive(Clone, Copy)]
struct CodecLimit(u64);
impl CodecLimit {
    fn max_pixels(self) -> u64 {
        self.0.saturating_sub(64 << 20) / 24
    }
}

pub(crate) struct Preview {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
}
#[derive(Default)]
pub(crate) struct Details {
    pub expected: bool,
    pub media: Option<Media>,
    pub preview: Option<Preview>,
}

fn jpeg(mut img: DynamicImage, orientation: Orientation) -> Option<Preview> {
    if img.width().max(img.height()) > 512 {
        img = img.thumbnail(512, 512);
    }
    img.apply_orientation(orientation);
    let rgb = img.into_rgb8();
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, 82)
        .encode_image(&rgb)
        .ok()?;
    (bytes.len() <= MAX_THUMB_BYTES).then_some(Preview {
        jpeg: bytes,
        width: rgb.width(),
        height: rgb.height(),
    })
}

fn capture_time(raw: Vec<u8>) -> Option<i64> {
    let exif = exif::Reader::new().read_raw(raw).ok()?;
    let text = |tag| match &exif.get_field(tag, exif::In::PRIMARY)?.value {
        exif::Value::Ascii(v) => std::str::from_utf8(v.first()?).ok(),
        _ => None,
    };
    let date = text(exif::Tag::DateTimeOriginal)?;
    // A local wall-clock value without its UTC offset doesn't identify a Unix timestamp.
    let offset = text(exif::Tag::OffsetTimeOriginal)?;
    let ms = DateTime::parse_from_str(&format!("{date}{offset}"), "%Y:%m:%d %H:%M:%S%:z")
        .ok()?
        .timestamp_millis();
    let sub = text(exif::Tag::SubSecTimeOriginal).unwrap_or("");
    let frac: String = sub
        .chars()
        .take_while(char::is_ascii_digit)
        .chain(std::iter::repeat('0'))
        .take(3)
        .collect();
    ms.checked_add(frac.parse().ok()?)
}

/// A seekable view whose end cannot grow. Some image codecs buffer the encoded stream; bound
/// that stream separately from the decoded-pixel budget, even if the source is being enlarged.
struct Window<'a> {
    file: &'a File,
    end: u64,
    pos: u64,
}
impl Read for Window<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let limit = (self.end.saturating_sub(self.pos)).min(buf.len() as u64) as usize;
        let n = sys::read_at(self.file, &mut buf[..limit], self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}
impl Seek for Window<'_> {
    fn seek(&mut self, how: SeekFrom) -> std::io::Result<u64> {
        let pos = match how {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
            SeekFrom::End(n) => self.end.checked_add_signed(n),
        };
        self.pos = pos.ok_or_else(|| std::io::Error::other("invalid image offset"))?;
        Ok(self.pos)
    }
}

// Decode large JPEGs with a reduced inverse DCT (1/2, 1/4 or 1/8), not an entire
// full-resolution RGB raster. Fall back for unsupported pixel types/encodings.
fn scaled_jpeg(
    file: &File,
    size: u64,
    budgets: &DecodeBudget,
    media: &mut Media,
) -> Option<Preview> {
    let mut decoder = jpeg_decoder::Decoder::new(BufReader::new(Window {
        file,
        end: size,
        pos: 0,
    }));
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    if info.width.max(info.height) < 1024 {
        return None;
    }
    let (w, h) = decoder.scale(512, 512).ok()?;
    let (w, h) = (u32::from(w), u32::from(h));
    // Sequential IDCT streams rows; progressive images also need a full coefficient store.
    let mut workspace = u64::from(w) * u64::from(h) * 16 + (2 << 20);
    if info.coding_process != jpeg_decoder::CodingProcess::DctSequential {
        workspace += u64::from(info.width) * u64::from(info.height) * 8;
    }
    let _work = budgets.pixels.take(workspace)?;
    decoder.set_max_decoding_buffer_size(workspace as usize);
    let image = match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => {
            DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, decoder.decode().ok()?)?)
        }
        jpeg_decoder::PixelFormat::L8 => {
            DynamicImage::ImageLuma8(image::GrayImage::from_raw(w, h, decoder.decode().ok()?)?)
        }
        jpeg_decoder::PixelFormat::CMYK32 => {
            let cmyk = decoder.decode().ok()?;
            let mut rgb = Vec::with_capacity((cmyk.len() / 4) * 3);
            for px in cmyk.as_chunks::<4>().0 {
                let k = u16::from(px[3]);
                rgb.push(((u16::from(px[0]) * k + 127) / 255) as u8);
                rgb.push(((u16::from(px[1]) * k + 127) / 255) as u8);
                rgb.push(((u16::from(px[2]) * k + 127) / 255) as u8);
            }
            DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, rgb)?)
        }
        _ => return None,
    };
    let orientation = decoder
        .exif_data()
        .and_then(Orientation::from_exif_chunk)
        .unwrap_or(Orientation::NoTransforms);
    media.taken_at_ms = decoder
        .exif_data()
        .and_then(|data| capture_time(data.to_vec()))
        .unwrap_or(0);
    (media.width, media.height) = if orientation.to_exif() >= 5 {
        (info.height.into(), info.width.into())
    } else {
        (info.width.into(), info.height.into())
    };
    jpeg(image, orientation)
}

/// The image adapter cannot set image-webp's metadata limit. Validate every RIFF
/// range (including animation frame subchunks) on the immutable bytes it will decode.
fn webp_chunks(mut bytes: &[u8], frame: bool) -> Option<()> {
    while !bytes.is_empty() {
        let id = bytes.get(..4)?;
        let n = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
        let body = bytes.get(8..8usize.checked_add(n)?)?;
        if matches!(id, b"EXIF" | b"XMP " | b"ICCP") && n > 1 << 20 {
            return None;
        }
        if id == b"ANMF" {
            if frame {
                return None;
            }
            webp_chunks(body.get(16..)?, true)?;
        }
        bytes = bytes.get(8usize.checked_add(n)?.checked_add(n % 2)?..)?;
    }
    Some(())
}

trait ImageInput: std::io::BufRead + Seek {}
impl<T: std::io::BufRead + Seek> ImageInput for T {}

fn builtin(
    file: &File,
    size: u64,
    fmt: ImageFormat,
    thumbs: bool,
    budgets: &DecodeBudget,
) -> Details {
    let mut media = Media {
        mime: fmt.to_mime_type().into(),
        ..Media::default()
    };
    let preview = (|| {
        if size > MAX_INPUT {
            return None;
        }
        let _encoded = budgets.encoded.take(size.saturating_add(HEADER_BUDGET))?;
        if fmt == ImageFormat::Jpeg
            && thumbs
            && let Some(preview) = scaled_jpeg(file, size, budgets, &mut media)
        {
            return Some(preview);
        }
        let view = Window {
            file,
            end: size,
            pos: 0,
        };
        let buf: Box<dyn ImageInput + '_> = if fmt == ImageFormat::WebP {
            let mut bytes = vec![0; size.try_into().ok()?];
            sys::read_exact_at(file, &mut bytes, 0).ok()?;
            if bytes.get(..4)? != b"RIFF" || bytes.get(8..12)? != b"WEBP" {
                return None;
            }
            let len = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
            bytes.truncate(8usize.checked_add(len)?);
            if bytes.len() != len + 8 {
                return None;
            }
            webp_chunks(bytes.get(12..)?, false)?;
            Box::new(std::io::Cursor::new(bytes))
        } else {
            Box::new(BufReader::new(view))
        };
        let mut reader = ImageReader::with_format(buf, fmt);
        let mut limits = image::Limits::default();
        // PNG passes this cap into its reader before header/metadata allocation.
        limits.max_alloc = Some(if fmt == ImageFormat::Png {
            HEADER_BUDGET
        } else {
            MAX_PIXELS_BYTES
        });
        limits.max_image_width = Some(65535);
        limits.max_image_height = Some(65535);
        reader.limits(limits);
        let mut decoder = reader.into_decoder().ok()?;
        let exif = decoder.exif_metadata().ok().flatten();
        let orientation = exif
            .as_deref()
            .and_then(Orientation::from_exif_chunk)
            .unwrap_or(Orientation::NoTransforms);
        media.taken_at_ms = exif.and_then(capture_time).unwrap_or(0);
        let (w, h) = decoder.dimensions();
        (media.width, media.height) = if orientation.to_exif() >= 5 {
            (h, w)
        } else {
            (w, h)
        };
        if !thumbs || decoder.total_bytes() > MAX_PIXELS_BYTES {
            return None;
        }
        // Reserve decoder workspace and resized output in addition to the destination raster.
        let _work = budgets
            .pixels
            .take(decoder.total_bytes().checked_mul(4)?.checked_add(1 << 20)?)?;
        jpeg(DynamicImage::from_decoder(decoder).ok()?, orientation)
    })();
    Details {
        expected: thumbs,
        media: Some(media),
        preview,
    }
}

/// Feed ffmpeg the already-open regular file, seekable on stdin. In particular do not let
/// a media playlist fetch URLs, adjacent local files, or use a path replaced during import.
fn output(
    program: &str,
    file: &File,
    args: &[&str],
    cap: usize,
    limit: CodecLimit,
) -> Option<Vec<u8>> {
    let mut input = file.try_clone().ok()?;
    input.rewind().ok()?;
    let mut cmd = codec_command(program, limit);
    let max_pixels = limit.max_pixels().to_string();
    cmd.args([
        "-v",
        "error",
        "-max_alloc",
        "33554432",
        "-cpucount",
        "1",
        "-max_pixels",
        &max_pixels,
        "-max_streams",
        "8",
        "-indexmem",
        "65536",
        "-probesize",
        "1048576",
        "-max_probe_packets",
        "32",
        "-analyzeduration",
        "1000000",
        "-protocol_whitelist",
        "fd",
        "-threads",
        "1",
    ])
    .args(args)
    // Keep only the executable search path. No inherited vault credentials, FFREPORT
    // log path, dynamic loader overrides or other application secrets in a codec.
    .env_clear()
    .env("PATH", std::env::var_os("PATH")?)
    .stdin(input)
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    collect(&mut cmd, cap, Duration::from_secs(30))
}

// Apply the platform's process limit as well as codec-specific input limits.
// Only constant arguments and the program name go through the wrapper, never
// the source name, a credential or input-derived shell text.
fn codec_command(program: &str, limit: CodecLimit) -> Command {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/usr/sbin/taskpolicy");
        cmd.args(["-m", &(limit.0 >> 20).to_string(), program]);
        cmd
    }
    #[cfg(windows)]
    {
        Command::new(program)
    }
    #[cfg(all(not(target_os = "macos"), not(windows)))]
    {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "ulimit -d \"$1\" || exit 1; shift; exec \"$@\"",
            "codec",
            &(limit.0 >> 10).to_string(),
            program,
        ]);
        cmd
    }
}

#[cfg(unix)]
fn collect(cmd: &mut Command, cap: usize, limit: Duration) -> Option<Vec<u8>> {
    use std::os::unix::process::CommandExt;
    use rustix::event::{PollFd, PollFlags, poll};
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use rustix::process::{Pid, Signal, kill_process_group};
    let end = Instant::now() + limit;
    let mut child = cmd.process_group(0).stdout(Stdio::piped()).spawn().ok()?;
    let result = (|| {
        let mut pipe = child.stdout.take()?;
        fcntl_setfl(&pipe, fcntl_getfl(&pipe).ok()? | OFlags::NONBLOCK).ok()?;
        let mut out = Vec::new();
        let mut buf = [0; 8192];
        loop {
            let left = end.checked_duration_since(Instant::now())?;
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) if n <= cap - out.len() => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let mut fds = [PollFd::new(&pipe, PollFlags::IN)];
                    match poll(&mut fds, Some(&left.try_into().ok()?)) {
                        Ok(0) => return None,
                        Ok(_) | Err(rustix::io::Errno::INTR) => (),
                        Err(_) => return None,
                    }
                }
                _ => return None,
            }
        }
        Some(out)
    })();
    // Do not reap the group leader while a descendant still has the pipe open: its
    // PID remains ours, even if the wrapper already exited. Never wait for pipe EOF
    // in cleanup (a descendant might have left the process group).
    if let Some(bytes) = result
        && let Ok(Some(status)) = child.wait_timeout(end.saturating_duration_since(Instant::now()))
    {
        return status.success().then_some(bytes);
    }
    if let Some(group) = Pid::from_raw(child.id() as i32) {
        let _ = kill_process_group(group, Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

#[cfg(windows)]
fn collect(cmd: &mut Command, cap: usize, limit: Duration) -> Option<Vec<u8>> {
    // ponytail: direct child kill only (no Job Object for descendants); upgrade
    // to JOBOBJECT_EXTENDED_LIMIT_INFORMATION for group cleanup + memory caps.
    let end = Instant::now() + limit;
    let mut child = cmd.stdout(Stdio::piped()).spawn().ok()?;
    let mut pipe = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut out = Vec::new();
        let mut buf = [0; 8192];
        while out.len() <= cap {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) if out.len() + n <= cap => out.extend_from_slice(&buf[..n]),
                Ok(_) => return None,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
        Some(out)
    });
    let status = child
        .wait_timeout(end.saturating_duration_since(Instant::now()))
        .ok()??;
    if !status.success() {
        return None;
    }
    reader.join().ok()?
}

fn mime(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "mp4" | "m4v" | "f4v" => "video/mp4",
        "mxf" => "application/mxf",
        "h264" | "avc" => "video/h264",
        "hevc" | "h265" => "video/h265",
        "y4m" => "video/x-yuv4mpeg",
        "mjpg" | "mjpeg" => "video/x-motion-jpeg",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mpg" | "mpeg" | "vob" => "video/mpeg",
        "mts" | "m2ts" | "ts" => "video/mp2t",
        "3gp" => "video/3gpp",
        "wmv" => "video/x-ms-wmv",
        "ogv" => "video/ogg",
        "flv" => "video/x-flv",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "jxl" => "image/jxl",
        "dng" => "image/dng",
        "cr2" => "image/x-canon-cr2",
        "nef" => "image/x-nikon-nef",
        "arw" => "image/x-sony-arw",
        _ => {
            return mime_guess::from_ext(ext)
                .first_raw()
                .filter(|m| is_media(m));
        }
    })
}

fn external(file: &File, hint: Option<&str>, thumbs: bool, budgets: &DecodeBudget) -> Details {
    // Probing may itself open a decoder. Hold the reservation through both
    // children and conversion of their output, including wait/reap on error.
    budgets
        .with_codec(|limit| probe_and_preview(file, hint, thumbs, limit))
        .unwrap_or_else(|| Details {
            expected: thumbs,
            media: hint.map(|mime| Media {
                mime: mime.into(),
                ..Default::default()
            }),
            preview: None,
        })
}

fn probe_and_preview(file: &File, hint: Option<&str>, thumbs: bool, limit: CodecLimit) -> Details {
    const FIELDS: &str = concat!(
        "stream=width,height:stream_side_data=rotation:stream_tags=creation_time:",
        "format=format_name,duration:format_tags=creation_time"
    );
    let probe = [
        "-select_streams",
        "v:0",
        "-show_entries",
        FIELDS,
        "-of",
        "json",
        "-i",
        "fd:",
    ];
    let json = output("ffprobe", file, &probe, 65536, limit)
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let stream = json.as_ref().and_then(|j| j["streams"].get(0));
    let format = json.as_ref().map(|j| &j["format"]);
    let detected = format
        .and_then(|v| v["format_name"].as_str())
        .and_then(|s| match s.split(',').next()? {
            "mov" => Some("video/mp4"),
            "matroska" => Some("video/x-matroska"),
            "mpegts" => Some("video/mp2t"),
            "tiff_pipe" => Some("image/tiff"),
            "bmp_pipe" => Some("image/bmp"),
            other => mime(other),
        });
    if hint.is_none() && stream.is_none() && (json.is_some() || !thumbs) {
        return Details::default();
    }
    let mut media = Media {
        mime: hint.or(detected).unwrap_or("").into(),
        ..Media::default()
    };
    if let Some(s) = stream {
        let dim = |field: &str| {
            s[field]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0)
        };
        (media.width, media.height) = (dim("width"), dim("height"));
        if s["side_data_list"].as_array().is_some_and(|list| {
            list.iter().any(|d| {
                d["rotation"]
                    .as_i64()
                    .is_some_and(|r| r.rem_euclid(180) == 90)
            })
        }) {
            std::mem::swap(&mut media.width, &mut media.height);
        }
        if !media.mime.starts_with("image/") {
            media.duration_ms = format
                .and_then(|v| v["duration"].as_str()?.parse::<f64>().ok())
                .map(|s| (s * 1000.0).round() as u64)
                .unwrap_or(0);
        }
        media.taken_at_ms = s["tags"]["creation_time"]
            .as_str()
            .or_else(|| format?["tags"]["creation_time"].as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp_millis())
            .unwrap_or(0);
    }
    let preview = thumbs
        .then(|| external_preview(file, &media, limit))
        .flatten();
    if hint.is_none() && stream.is_none() && preview.is_none() {
        return Details {
            expected: thumbs,
            ..Default::default()
        };
    }
    Details {
        expected: thumbs,
        media: Some(media),
        preview,
    }
}

fn external_preview(file: &File, media: &Media, limit: CodecLimit) -> Option<Preview> {
    if u64::from(media.width) * u64::from(media.height) > limit.max_pixels() {
        return None;
    }
    output(
        "ffmpeg",
        file,
        &[
            "-nostdin",
            "-filter_threads",
            "1",
            "-skip_frame",
            "nokey",
            "-i",
            "fd:",
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-vf",
            "scale='min(512,iw)':'min(512,ih)':force_original_aspect_ratio=decrease",
            "-an",
            "-sn",
            "-threads",
            "1",
            "-f",
            "image2pipe",
            "-c:v",
            "png",
            "-compression_level",
            "1",
            "pipe:1",
        ],
        3 << 20,
        limit,
    )
    .and_then(|b| image::load_from_memory_with_format(&b, ImageFormat::Png).ok())
    .and_then(|img| jpeg(img, Orientation::NoTransforms))
}

fn is_media(mime: &str) -> bool {
    mime.starts_with("video/") || mime.starts_with("image/")
}

// Some containers have many brands, or no brand at all. Treat a container signature as a
// reason to ask ffprobe, not as proof that the file has a video stream.
fn container(buf: &[u8]) -> bool {
    matches!(
        buf.get(4..8),
        Some(b"ftyp" | b"free" | b"wide" | b"moov" | b"mdat" | b"skip")
    ) || buf.starts_with(b"\x1a\x45\xdf\xa3")
        || buf.starts_with(b"OggS")
        || buf.starts_with(b"\x06\x0e\x2b\x34") // SMPTE universal label (MXF)
        || buf.starts_with(b"YUV4MPEG2")
        || buf.starts_with(b"nut/multimedia container\0")
        || buf.starts_with(b"\0\0\0\x01")
        || buf.starts_with(b"\0\0\x01")
        || [(0, 188), (4, 192), (0, 204)]
            .iter()
            .any(|&(i, stride)| (0..3).all(|n| buf.get(i + n * stride) == Some(&0x47)))
}

pub(crate) enum Input {
    Builtin(ImageFormat, bool), // true if identified by signature rather than suffix
    External {
        hint: Option<&'static str>,
        bmff: bool,
    },
    Other,
}

pub(crate) fn identify(path: &Path, file: &File) -> Input {
    let mut prefix = [0; 4096];
    let n = sys::read_at(file, &mut prefix, 0).unwrap_or(0);
    let buf = &prefix[..n];
    let sniffed = infer::get(buf)
        .map(|kind| kind.mime_type())
        .filter(|m| is_media(m));
    let ambiguous = container(buf);
    let signature = image::guess_format(buf).ok();
    let fmt = signature.or_else(|| {
        (sniffed.is_none() && !ambiguous)
            .then(|| ImageFormat::from_path(path).ok())
            .flatten()
    });
    if let Some(
        fmt @ (ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP | ImageFormat::Gif),
    ) = fmt
    {
        return Input::Builtin(fmt, signature.is_some());
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let hint = fmt
        .map(|f| f.to_mime_type())
        .or(sniffed)
        .or_else(|| mime(&ext));
    if hint.is_some() || ambiguous {
        Input::External {
            hint,
            bmff: buf.get(4..8) == Some(b"ftyp"),
        }
    } else {
        Input::Other
    }
}

impl Input {
    pub fn inspect(self, file: &File, size: u64, thumbs: bool, budgets: &DecodeBudget) -> Details {
        match self {
            Self::Other => Details::default(),
            Self::Builtin(fmt, signature) => {
                let details = builtin(file, size, fmt, thumbs, budgets);
                if signature || details.media.as_ref().is_some_and(|m| m.width > 0) {
                    return details;
                }
                // A suffix alone may have selected the wrong decoder.
                let probed = external(file, None, thumbs, budgets);
                if probed.media.is_some() {
                    probed
                } else {
                    details
                }
            }
            Self::External { hint, bmff } => {
                if bmff
                    && let Some(mime @ ("video/mp4" | "video/quicktime")) = hint
                    && let Some(media) = mp4::inspect(file, size, mime)
                {
                    let preview = thumbs
                        .then(|| {
                            budgets
                                .with_codec(|limit| external_preview(file, &media, limit))
                                .flatten()
                        })
                        .flatten();
                    return Details {
                        expected: thumbs,
                        media: Some(media),
                        preview,
                    };
                }
                external(file, hint, thumbs, budgets)
            }
        }
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;

    #[test]
    fn no_decoder_workspace_left_by_index_is_an_optional_failure() {
        let budgets = DecodeBudget {
            encoded: Budget::new(MAX_INPUT),
            pixels: Budget::new(0),
        };
        let file = tempfile::tempfile().unwrap();
        let details = external(&file, Some("video/mp4"), true, &budgets);
        assert!(details.expected && details.preview.is_none());
    }

    #[test]
    fn helper_exit_does_not_leave_reader_waiting_on_inherited_stdout() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 300 & exit 0"]);
        assert!(collect(&mut cmd, 10, Duration::from_millis(250)).is_none());
    }

    #[test]
    fn webp_metadata_must_fit_input_and_allowance_before_decode() {
        let mut chunk = b"EXIF\x02\x00\x00\x00ab".to_vec();
        assert!(webp_chunks(&chunk, false).is_some());
        assert!(webp_chunks(&chunk[..chunk.len() - 1], false).is_none());
        let n = (1u32 << 20) + 2;
        chunk[4..8].copy_from_slice(&n.to_le_bytes());
        chunk.resize(8 + n as usize, 0);
        assert!(webp_chunks(&chunk, false).is_none());
    }
}
