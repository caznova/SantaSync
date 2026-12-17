use std::fs::{self, File};
use std::process::Command;

use image::{DynamicImage, ImageEncoder, ImageFormat, Rgb, RgbImage, codecs::jpeg::JpegEncoder};
use ssync_net::CallKind;
use ssync_writer::ImportOptions;
use tempfile::tempdir;

use super::support::*;

fn split_image() -> RgbImage {
    RgbImage::from_fn(800, 400, |x, _| {
        if x < 400 {
            Rgb([255, 0, 0])
        } else {
            Rgb([0, 0, 255])
        }
    })
}

#[test]
fn four_builtin_formats_oriented_clean_baseline_jpeg_and_optional_failure() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let img = split_image();
    let mut enc = JpegEncoder::new(File::create(src.path().join("rotate.jpg")).unwrap());
    // Little-endian TIFF: IFD0, one SHORT tag (Orientation=6, rotate 90 clockwise).
    enc.set_exif_metadata(vec![
        b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
    ])
    .unwrap();
    enc.encode_image(&img).unwrap();
    drop(enc);
    for (name, fmt) in [
        ("a.png", ImageFormat::Png),
        ("a.gif", ImageFormat::Gif),
        ("a.webp", ImageFormat::WebP),
    ] {
        DynamicImage::ImageRgb8(img.clone())
            .save_with_format(src.path().join(name), fmt)
            .unwrap();
    }
    fs::write(src.path().join("broken.png"), b"not a png").unwrap();
    let report = w
        .import(src.path(), state.path(), &ImportOptions::default(), |_| {})
        .unwrap();
    assert!(report.is_success());
    assert_eq!((report.imported_files, report.thumbnail_failures), (5, 1));
    for (name, mime, rotated) in [
        ("a.png", "image/png", false),
        ("a.gif", "image/gif", false),
        ("a.webp", "image/webp", false),
        ("rotate.jpg", "image/jpeg", true),
    ] {
        let file = &file_info(&r, name)[0];
        let media = file.media.as_ref().unwrap();
        assert_eq!(media.mime, mime);
        assert_eq!(
            (media.width, media.height),
            if rotated { (400, 800) } else { (800, 400) }
        );
        assert_eq!(decrypt(&r, file), fs::read(src.path().join(name)).unwrap());
        let bytes = thumbnail(&r, file);
        assert!(bytes.len() <= 1 << 20);
        assert!(!bytes.windows(4).any(|w| w == b"Exif"));
        assert!(
            bytes.windows(2).any(|w| w == [255, 192]),
            "no baseline SOF0"
        );
        let thumb = image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg)
            .unwrap()
            .into_rgb8();
        let t = file.thumb.as_ref().unwrap();
        assert_eq!((t.width, t.height), thumb.dimensions());
        assert_eq!(
            thumb.dimensions(),
            if rotated { (256, 512) } else { (512, 256) }
        );
        let (red, blue) = if rotated {
            (thumb.get_pixel(128, 32), thumb.get_pixel(128, 480))
        } else {
            (thumb.get_pixel(32, 128), thumb.get_pixel(480, 128))
        };
        assert!(red[0] > 200 && red[2] < 50 && blue[2] > 200 && blue[0] < 50);
    }
    let broken = file_info(&r, "broken.png");
    assert!(broken[0].thumb.is_none());
    assert_eq!(decrypt(&r, &broken[0]), b"not a png");
    let puts = r.call_count(CallKind::PutBlob);
    let again = w
        .import(src.path(), state.path(), &ImportOptions::default(), |_| {})
        .unwrap();
    assert_eq!(again.unchanged_files, 5);
    assert_eq!(r.call_count(CallKind::PutBlob), puts);
}

#[test]
fn scaled_jpeg_uses_original_dimensions_and_applies_exif() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let img = RgbImage::from_fn(1600, 800, |x, _| {
        if x < 800 {
            Rgb([255, 0, 0])
        } else {
            Rgb([0, 0, 255])
        }
    });
    let mut encoder = JpegEncoder::new(File::create(src.path().join("wide.jpg")).unwrap());
    encoder
        .set_exif_metadata(vec![
            b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0,
            0,
        ])
        .unwrap();
    encoder.encode_image(&img).unwrap();
    drop(encoder);
    let report = writer(&r)
        .import(src.path(), state.path(), &ImportOptions::default(), |_| {})
        .unwrap();
    assert!(report.is_success());
    assert_eq!(report.thumbnail_failures, 0);
    let f = &file_info(&r, "wide.jpg")[0];
    let m = f.media.as_ref().unwrap();
    assert_eq!((m.width, m.height), (800, 1600));
    let thumb = image::load_from_memory(&thumbnail(&r, f))
        .unwrap()
        .into_rgb8();
    assert_eq!(thumb.dimensions(), (256, 512));
    assert!(thumb.get_pixel(128, 32)[0] > 200);
    assert!(thumb.get_pixel(128, 480)[2] > 200);
}

#[test]
fn ffmpeg_video_and_other_image_with_ffprobe_metadata() {
    // Optional system integration; do exercise it when installed (including the build machine).
    if ["ffmpeg", "ffprobe"]
        .iter()
        .any(|p| Command::new(p).arg("-version").output().is_err())
    {
        eprintln!("ffmpeg tools not installed");
        return;
    }
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    for (name, codec) in [("movie.mp4", "mpeg4"), ("image.tiff", "tiff")] {
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "color=red:size=640x320:duration=1:rate=10",
            "-threads",
            "1",
            "-c:v",
            codec,
        ]);
        if codec == "tiff" {
            cmd.args(["-frames:v", "1"]);
        } else {
            cmd.args(["-metadata", "creation_time=2023-01-02T03:04:05Z"]);
        }
        assert!(cmd.arg(src.path().join(name)).status().unwrap().success());
    }
    let report = writer(&r)
        .import(src.path(), state.path(), &ImportOptions::default(), |_| {})
        .unwrap();
    assert_eq!((report.imported_files, report.thumbnail_failures), (2, 0));
    for (name, mime) in [("movie.mp4", "video/mp4"), ("image.tiff", "image/tiff")] {
        let file = &file_info(&r, name)[0];
        let meta = file.media.as_ref().unwrap();
        assert_eq!(meta.mime, mime);
        assert_eq!((meta.width, meta.height), (640, 320));
        if name == "movie.mp4" {
            assert_eq!(meta.duration_ms, 1000);
            assert_eq!(meta.taken_at_ms, 1_672_628_645_000);
        }
        let thumb = image::load_from_memory(&thumbnail(&r, file))
            .unwrap()
            .into_rgb8();
        assert_eq!(thumb.dimensions(), (512, 256));
        assert!(thumb.get_pixel(0, 0)[0] > 200);
    }
}

#[test]
fn rejected_thumbnail_put_fails_the_file_until_the_blob_is_uploaded() {
    use ssync_net::Remote;
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = src.path().join("pic.png");
    split_image().save(&path).unwrap();
    // read_log, PUT chunk: reject the thumbnail PUT only.
    r.fail_after(2, 1, ssync_net::RemoteError::InsufficientStorage);
    let run = || w.import(src.path(), state.path(), &ImportOptions::default(), |_| {});
    assert!(run().is_err());
    assert_eq!(r.log_head().unwrap(), 0);
    assert_eq!(r.blob_ids().len(), 1);
    let report = run().unwrap();
    assert!(report.is_success());
    assert_eq!((report.imported_files, report.thumbnail_failures), (1, 0));
    let f = &file_info(&r, "pic.png")[0];
    assert!(f.thumb.is_some());
    assert_eq!(decrypt(&r, f), fs::read(path).unwrap());
    assert_eq!(r.blob_ids().len(), 2);
}

#[test]
fn a_blob_specific_thumbnail_refusal_does_not_drop_a_healthy_sibling() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    split_image().save(src.path().join("a.png")).unwrap();
    // Even with one worker the acknowledged, healthy files still need a log append.
    put_files(src.path(), &[("z", b"")]);
    r.fail_after(2, 1, ssync_net::RemoteError::HashMismatch);
    let result = w.import(
        src.path(),
        state.path(),
        &ImportOptions {
            jobs: 1,
            ..Default::default()
        },
        |_| {},
    );
    assert!(!result.as_ref().is_ok_and(|report| report.is_success()));
    assert!(file_info(&r, "a.png").is_empty());
    assert_eq!(
        file_info(&r, "z").len(),
        1,
        "unrelated file not committed: {result:?}"
    );
}

#[test]
fn made_thumbnail_fences_an_earlier_uncommitted_copy_of_the_same_bytes() {
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return;
    }
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    // A transport stream with stuffing before its first sync packet. Only
    // the suffix of the second path selects the external decoder.
    let movie = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=red:s=32x32:d=1:r=25",
            "-threads",
            "1",
            "-c:v",
            "mpeg2video",
            "-f",
            "mpegts",
            "pipe:1",
        ])
        .output()
        .unwrap();
    assert!(movie.status.success());
    let mut bytes = vec![0x44; 64];
    bytes.extend(movie.stdout);
    put_files(src.path(), &[("a.bin", &bytes), ("z.ts", &bytes)]);
    let report = writer(&r)
        .import(
            src.path(),
            state.path(),
            &ImportOptions {
                jobs: 1,
                ..Default::default()
            },
            |_| {},
        )
        .unwrap();
    assert!(
        file_info(&r, "z.ts")[0].thumb.is_some(),
        "fixture did not make a preview: {report:?}"
    );
    assert!(
        file_info(&r, "a.bin").iter().all(|f| f.thumb.is_some()),
        "committed a queued copy without its now-obligatory thumbnail: {report:?}"
    );
}

#[test]
fn no_thumbs_keeps_media_information() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    split_image().save(src.path().join("pic.png")).unwrap();
    let report = writer(&r)
        .import(src.path(), state.path(), &super::opts(), |_| {})
        .unwrap();
    assert_eq!(report.thumbnail_failures, 0);
    let f = &file_info(&r, "pic.png")[0];
    assert!(f.thumb.is_none());
    assert_eq!(f.media.as_ref().unwrap().width, 800);
}
