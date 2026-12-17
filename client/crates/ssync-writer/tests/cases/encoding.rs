//! Encoding qualification for CLI imports: which chunks the adaptive v2 writer compresses,
//! what each decision costs in stored and transmitted bytes, and that every outcome reads back.
//! `WRITERQUAL` lines are the measurements recorded under `crates/ssync-writer/evidence/writer-qual/`.
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use super::{opts, support::*};
use ssync_format::blob::{CHUNK_V2_OVERHEAD, WRITER_CHUNK_SIZE, open_file_chunk};
use ssync_format::record::{FileInfo, op};
use ssync_format::verify_blob_id;
use ssync_net::{CallKind, HttpRemote, MemoryRemote, Remote, RemoteError};
use ssync_writer::ImportOptions;
use tempfile::tempdir;

const CS: usize = WRITER_CHUNK_SIZE as usize;
const OVERHEAD: u64 = CHUNK_V2_OVERHEAD as u64;

fn fill(seed: u64, offset: u64, out: &mut [u8]) {
    let mut h = blake3::Hasher::new();
    h.update(&seed.to_le_bytes());
    let mut xof = h.finalize_xof();
    xof.set_position(offset);
    xof.fill(out);
}
/// High entropy: no Zstd credit.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0; len];
    fill(seed, 0, &mut out);
    out
}
/// Four bits per byte: Zstd keeps roughly half.
fn hex(out: &mut [u8]) {
    for b in out {
        *b = b"0123456789abcdef"[usize::from(*b & 15)];
    }
}
fn text(seed: u64, len: usize) -> Vec<u8> {
    let mut out = noise(seed, len);
    hex(&mut out);
    out
}
/// About 7.4 bits per byte: passes the 7.5-bit probe but cannot save 10%.
fn marginal(seed: u64, len: usize) -> Vec<u8> {
    let mut out = noise(seed, len);
    for b in &mut out {
        *b = ((u16::from(*b) * 176) >> 8) as u8;
    }
    out
}
fn join(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

struct Case {
    name: &'static str,
    data: Vec<u8>,
    /// Expected v2 flag of each chunk with compression enabled.
    flags: &'static [u8],
    why: &'static str,
}

fn corpus() -> Vec<Case> {
    let case = |name, data, flags, why| Case {
        name,
        data,
        flags,
        why,
    };
    let mut container = b"\0\0\0\x18ftypmp42".to_vec();
    container.resize(CS + 1000, 0);
    vec![
        case("notes.txt", text(1, 300_000), &[1], "saving"),
        case("zeros.bin", vec![0; CS + 1000], &[1, 1], "saving"),
        case("small.txt", vec![b'a'; 200], &[1], "saving"),
        case("dir.zip/readme", text(9, 300_000), &[1], "saving"),
        case(
            "mixed.dat",
            join(&[&noise(5, CS), &text(6, 100_000)]),
            &[0, 1],
            "per-chunk: probe skip, then saving",
        ),
        case(
            "clip",
            container,
            &[0, 1],
            "per-chunk: magic skip, then saving",
        ),
        case("noise.bin", noise(2, CS + 1000), &[0, 0], "probe skip"),
        case("empty.txt", Vec::new(), &[], "no chunk"),
        case("tiny.txt", b"a".to_vec(), &[0], "tried, not smaller"),
        case(
            "marginal.dat",
            marginal(4, 1 << 20),
            &[0],
            "tried, under 10%",
        ),
        case(
            "head-zero.dat",
            join(&[&[0; 4096], &noise(8, 1 << 20)]),
            &[0],
            "tried, under 10%",
        ),
        case(
            "head-noise.dat",
            join(&[&noise(7, 4096), &vec![0; 1 << 20]]),
            &[0],
            "probe skip: saving missed",
        ),
        case(
            "Photo.JPG",
            text(3, 300_000),
            &[0],
            "name skip: saving missed",
        ),
        case(
            "scan.pdf",
            text(10, 300_000),
            &[0],
            "name skip: saving missed",
        ),
        case(
            "archive.tar.gz",
            text(11, 300_000),
            &[0],
            "name skip: saving missed",
        ),
        case(
            "gzip-magic",
            join(&[b"\x1f\x8b", &text(12, 300_000)]),
            &[0],
            "magic skip: saving missed",
        ),
    ]
}

fn latest(remote: &dyn Remote, name: &str) -> FileInfo {
    let leaf = name.rsplit('/').next().unwrap();
    records(remote)
        .into_iter()
        .flat_map(|(_, r)| r.ops)
        .filter_map(|op| match op.kind {
            Some(op::Kind::Put(p)) if p.name == leaf => p.file,
            _ => None,
        })
        .next_back()
        .unwrap_or_else(|| panic!("{name} not imported"))
}

/// (flag, stored length) of every chunk.
fn chunks(remote: &MemoryRemote, file: &FileInfo) -> Vec<(u8, u64)> {
    (0..file.chunk_id_count() as u64)
        .map(|i| {
            let blob = remote.get_blob(&file.chunk_id(i).unwrap()).unwrap();
            assert_eq!(blob[0], 2, "v2 chunk");
            (blob[1], blob.len() as u64)
        })
        .collect()
}

#[test]
fn corpus_compression_decisions_exact_stored_bytes_and_round_trip() {
    let src = tempdir().unwrap();
    let corpus = corpus();
    for c in &corpus {
        put_files(src.path(), &[(c.name, &c.data)]);
    }
    let plain: u64 = corpus.iter().map(|c| c.data.len() as u64).sum();
    let count: u64 = corpus.iter().map(|c| c.flags.len() as u64).sum();
    let mut stored = [0u64; 2];
    for (run, compression) in [true, false].into_iter().enumerate() {
        let r = server();
        let state = tempdir().unwrap();
        let options = ImportOptions {
            compression,
            ..opts()
        };
        let report = writer(&r)
            .import(src.path(), state.path(), &options, |_| {})
            .unwrap();
        assert!(report.is_success(), "{report:?}");
        assert_eq!(report.imported_files, corpus.len() as u64);
        let mut total = 0;
        for c in &corpus {
            let file = latest(&r, c.name);
            assert_eq!(file.format_version, 2, "{}", c.name);
            assert_eq!(file.chunk_size, WRITER_CHUNK_SIZE, "{}", c.name);
            assert!(file.key_slots.is_empty() && file.chunk_key_slots.is_empty());
            let actual = chunks(&r, &file);
            let flags: Vec<u8> = actual.iter().map(|c| c.0).collect();
            if compression {
                assert_eq!(flags, c.flags, "{}: {}", c.name, c.why);
            } else {
                assert!(
                    flags.iter().all(|&f| f == 0),
                    "{} with compression off",
                    c.name
                );
            }
            for (i, &(flag, len)) in actual.iter().enumerate() {
                let plain = c.data[i * CS..].len().min(CS) as u64;
                if flag == 0 {
                    // A skipped or discarded attempt costs exactly the raw frame: a true no-op.
                    assert_eq!(len, plain + OVERHEAD, "{} chunk {i}", c.name);
                } else {
                    assert!(
                        (len - OVERHEAD) * 10 < plain * 9,
                        "{} chunk {i} kept {len} of {plain}",
                        c.name
                    );
                }
            }
            assert_eq!(decrypt(&r, &file), c.data, "{}", c.name);
            let bytes: u64 = actual.iter().map(|c| c.1).sum();
            total += bytes;
            if compression {
                println!(
                    "WRITERQUAL corpus name={} plain={} chunks={} flags={flags:?} stored={bytes} raw={} class=\"{}\"",
                    c.name,
                    c.data.len(),
                    flags.len(),
                    c.data.len() as u64 + OVERHEAD * flags.len() as u64,
                    c.why
                );
            }
        }
        let stats = r.stats().unwrap();
        assert_eq!(stats.blob_bytes, total, "no blob outside the manifests");
        assert_eq!(stats.blob_count, count);
        assert_eq!(r.call_count(CallKind::PutBlob) as u64, count);
        stored[run] = total;
    }
    assert_eq!(stored[1], plain + OVERHEAD * count, "raw control is exact");
    assert!(stored[0] < stored[1]);
    println!(
        "WRITERQUAL corpus-total plain={plain} chunks={count} stored_on={} stored_off={} saved={}",
        stored[0],
        stored[1],
        stored[1] - stored[0]
    );
}

#[test]
fn resume_keeps_each_chunk_encoding_when_the_option_changes() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let data = join(&[&text(20, CS), &text(21, 4321)]);
    put_files(src.path(), &[("large.txt", &data)]);
    let on = ImportOptions { jobs: 1, ..opts() };
    // read_log and PUT #0 succeed. Fail before PUT #1.
    r.fail_after(2, 1, RemoteError::Network("offline".into()));
    assert!(w.import(src.path(), state.path(), &on, |_| {}).is_err());
    let first = r.blob_ids();
    assert_eq!(first.len(), 1);
    assert_eq!(r.get_blob(&first[0]).unwrap()[1], 1);
    let off = ImportOptions {
        compression: false,
        ..on
    };
    let report = w.import(src.path(), state.path(), &off, |_| {}).unwrap();
    assert!(report.is_success(), "{report:?}");
    let file = latest(&r, "large.txt");
    assert_eq!(file.chunk_id(0).unwrap(), first[0], "present prefix reused");
    let actual = chunks(&r, &file);
    assert_eq!([actual[0].0, actual[1].0], [1, 0]);
    assert_eq!(actual[1].1, 4321 + OVERHEAD);
    // The refused PUT is counted too; the present chunk is never sent again.
    assert_eq!(r.call_count(CallKind::PutBlob), 3);
    assert_eq!(r.blob_ids().len(), 2);
    assert_eq!(decrypt(&r, &file), data);
}

/// CLI import has no same-node delta: an unchanged file costs nothing, any edit costs the
/// whole file again as a new node while the previous version stays stored.
#[test]
fn unchanged_reimport_sends_nothing_and_a_small_edit_resends_the_whole_file() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let mut data = noise(30, 3 * CS);
    put_files(src.path(), &[("data.bin", &data)]);
    w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    let a = latest(&r, "data.bin");
    let full = 3 * (CS as u64 + OVERHEAD);
    let before = r.stats().unwrap();
    assert_eq!(before.blob_bytes, full);
    let calls = |kind| r.call_count(kind);
    let (puts, appends) = (calls(CallKind::PutBlob), calls(CallKind::AppendLog));
    let again = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!((again.imported_files, again.unchanged_files), (0, 1));
    assert_eq!(calls(CallKind::PutBlob), puts);
    assert_eq!(calls(CallKind::AppendLog), appends);
    assert_eq!(r.stats().unwrap().blob_bytes, full);

    // 1% of the file, inside the last chunk only.
    let edit = data.len() / 100;
    let at = 2 * CS + 1000;
    fill(31, 0, &mut data[at..at + edit]);
    put_files(src.path(), &[("data.bin", &data)]);
    let edited = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!((edited.imported_files, edited.unchanged_files), (1, 0));
    let b = latest(&r, "data.bin");
    assert_ne!(a.file_key, b.file_key);
    assert!(b.key_slots.is_empty());
    for i in 0..3 {
        assert_ne!(a.chunk_id(i), b.chunk_id(i), "chunk {i} is not reused");
    }
    assert_eq!(calls(CallKind::PutBlob) - puts, 3);
    let after = r.stats().unwrap();
    assert_eq!(after.blob_bytes - before.blob_bytes, full);
    assert_eq!(decrypt(&r, &b), data);
    assert_eq!(
        decrypt(&r, &a).len(),
        data.len(),
        "previous version still stored"
    );
    println!(
        "WRITERQUAL edit source={} changed={edit} unchanged_PUT_bytes=0 edit_PUT_bytes={} ratio={:.3}% reused_chunks=0/3",
        data.len(),
        full,
        full as f64 / data.len() as f64 * 100.0
    );
}

struct Peer(Child);
impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
/// Loopback TCP relay counting every payload byte in each direction: request lines,
/// headers, probes, log publication and blob bodies.
struct Tap {
    url: String,
    up: Arc<AtomicU64>,
    down: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Tap {
    fn new(addr: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let (up, down) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let stop = Arc::new(AtomicBool::new(false));
        let (ups, downs, stopped) = (up.clone(), down.clone(), stop.clone());
        let relay = |mut from: TcpStream, mut to: TcpStream, count: Arc<AtomicU64>| {
            thread::spawn(move || {
                let mut buf = vec![0; 65536];
                while let Ok(n) = from.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    // Count before forwarding: a reply cannot race the count.
                    count.fetch_add(n as u64, Ordering::SeqCst);
                    if to.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                let _ = to.shutdown(Shutdown::Write);
            });
        };
        let worker = thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let client = match listener.accept() {
                    Ok((client, _)) => client,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => panic!("tap: {e}"),
                };
                client.set_nonblocking(false).unwrap();
                let server = TcpStream::connect(&addr).unwrap();
                relay(
                    client.try_clone().unwrap(),
                    server.try_clone().unwrap(),
                    ups.clone(),
                );
                relay(server, client, downs.clone());
            }
        });
        Self {
            url,
            up,
            down,
            stop,
            worker: Some(worker),
        }
    }
    fn sent(&self) -> u64 {
        self.up.load(Ordering::SeqCst)
    }
    fn received(&self) -> u64 {
        self.down.load(Ordering::SeqCst)
    }
}
impl Drop for Tap {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

fn peak_rss() -> u64 {
    use nix::sys::resource::{UsageWho, getrusage};
    let raw = getrusage(UsageWho::RUSAGE_SELF).unwrap().max_rss() as u64;
    if cfg!(target_os = "macos") {
        raw
    } else {
        raw * 1024
    }
}

fn generate(path: &Path, seed: u64, len: u64, as_text: bool) {
    let mut out = fs::File::create(path).unwrap();
    let mut block = vec![0; 1 << 20];
    let mut at = 0;
    while at < len {
        let n = (len - at).min(block.len() as u64) as usize;
        fill(seed, at, &mut block[..n]);
        if as_text {
            hex(&mut block[..n]);
        }
        out.write_all(&block[..n]).unwrap();
        at += n as u64;
    }
    out.sync_all().unwrap();
}
fn overwrite(path: &Path, seed: u64, at: u64, len: u64, as_text: bool) {
    let mut block = vec![0; len as usize];
    fill(seed, 0, &mut block);
    if as_text {
        hex(&mut block);
    }
    let mut out = fs::OpenOptions::new().write(true).open(path).unwrap();
    out.seek(SeekFrom::Start(at)).unwrap();
    out.write_all(&block).unwrap();
    out.sync_all().unwrap();
}
fn file_hash(path: &Path) -> blake3::Hash {
    let mut h = blake3::Hasher::new();
    let mut input = fs::File::open(path).unwrap();
    let mut block = vec![0; 1 << 20];
    loop {
        let n = input.read(&mut block).unwrap();
        if n == 0 {
            return h.finalize();
        }
        h.update(&block[..n]);
    }
}
/// Fetch, authenticate and decode one chunk at a time. Returns (flagged chunks, stored bytes).
fn restore(remote: &dyn Remote, file: &FileInfo, source: &Path) -> (u64, u64) {
    let vault = fixture().header.vault_id();
    let mut h = blake3::Hasher::new();
    let (mut flagged, mut stored, mut size) = (0, 0, 0);
    for i in 0..file.chunk_id_count() as u64 {
        let id = file.chunk_id(i).unwrap();
        let blob = remote.get_blob(&id).unwrap();
        verify_blob_id(&blob, &id).unwrap();
        flagged += u64::from(blob[1]);
        stored += blob.len() as u64;
        let plain = open_file_chunk(file, vault, i, &blob).unwrap();
        size += plain.len() as u64;
        h.update(&plain);
    }
    assert_eq!(size, file.size);
    assert_eq!(h.finalize().as_bytes().as_slice(), file.content_hash);
    assert_eq!(h.finalize(), file_hash(source), "{}", source.display());
    (flagged, stored)
}

fn peer(dir: &Path, token: &str) -> (Peer, String) {
    let mut peer = Peer(
        Command::new(std::env::var_os("SSYNC_SERVER_BIN").expect("set SSYNC_SERVER_BIN"))
            .arg("--data-dir")
            .arg(dir)
            .args(["--listen", "127.0.0.1:0", "--enable-limits"])
            .env("SSYNC_TOKENS", token)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(peer.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line
        .trim()
        .strip_prefix("listening on ")
        .expect("server ready")
        .to_string();
    (peer, addr)
}
const TOKEN: &str = "local-writerqual-disposable-fixture-token-0123456789";

/// Observation, not a pass/fail gate on the first run: with default `jobs`, four 4 MiB PUTs
/// can be in flight, above the pinned server's default two uploads per credential. Records
/// what the CLI transport (`ImportRetries`) does with the refusal and that a rerun within
/// the limit completes without resending what already landed.
#[test]
#[ignore = "requires SSYNC_SERVER_BIN pinned server; upload_busy observation with limits on"]
fn real_wire_default_jobs_against_upload_limit() {
    // macOS control socket path must remain short.
    let server_dir = tempfile::Builder::new()
        .prefix("wq-")
        .tempdir_in("/tmp")
        .unwrap();
    let (_peer, addr) = peer(server_dir.path(), TOKEN);
    let remote = ssync_writer::ImportRetries::new(
        HttpRemote::new(&format!("http://{addr}"), TOKEN).unwrap(),
    );
    let direct = HttpRemote::new(&format!("http://{addr}"), TOKEN).unwrap();
    direct
        .create_vault(&fixture().header.to_json().unwrap())
        .unwrap();
    let w = writer(&remote);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    for i in 0..8u64 {
        generate(
            &src.path().join(format!("f{i}.bin")),
            50 + i,
            CS as u64,
            false,
        );
    }
    let first = w.import(src.path(), state.path(), &opts(), |_| {});
    let landed = direct.stats().unwrap();
    let outcome = match &first {
        Ok(report) => format!("ok imported={}", report.imported_files),
        Err(e) => format!("error {e:?}"),
    };
    println!(
        "WRITERQUAL busy jobs=16 files=8 outcome=\"{outcome}\" blobs_landed={} log_head={}",
        landed.blob_count, landed.log_head
    );
    if let Err(e) = &first {
        assert!(
            matches!(e, ssync_writer::Error::Remote(RemoteError::RateLimited { code, .. }) if code == "upload_busy"),
            "{e:?}"
        );
    }
    thread::sleep(Duration::from_secs(2));
    let limited = ImportOptions { jobs: 2, ..opts() };
    let report = w
        .import(src.path(), state.path(), &limited, |_| {})
        .unwrap();
    assert!(report.is_success(), "{report:?}");
    let done = direct.stats().unwrap();
    // Every landed candidate is reused: eight blobs in total, none orphaned.
    assert_eq!(done.blob_count, 8);
    assert_eq!(done.blob_bytes, 8 * (CS as u64 + OVERHEAD));
    for i in 0..8 {
        let name = format!("f{i}.bin");
        restore(&direct, &latest(&direct, &name), &src.path().join(&name));
    }
    println!(
        "WRITERQUAL busy jobs=2 rerun imported={} unchanged={} blob_count={} blob_bytes={}",
        report.imported_files, report.unchanged_files, done.blob_count, done.blob_bytes
    );
}

/// Run alone: `SSYNC_SERVER_BIN=... cargo test -p ssync-writer --test writer -- --ignored
/// --nocapture --test-threads=1 real_wire_corpus`. Peak RSS is a process high-water mark.
#[test]
#[ignore = "requires SSYNC_SERVER_BIN pinned server; real HTTP wire, restore and peak RSS gate"]
fn real_wire_corpus_edit_and_restore_with_bounded_memory() {
    let mib: u64 = std::env::var("SSYNC_WRITER_QUAL_MIB")
        .map_or(320, |v| v.parse().expect("file size in MiB"));
    assert!((16..=8192).contains(&mib));
    let size = mib << 20;
    let chunk = ssync_format::blob::adaptive_chunk_size(size, false).unwrap();
    let count = size.div_ceil(u64::from(chunk));
    // macOS control socket path must remain short.
    let server_dir = tempfile::Builder::new()
        .prefix("wq-")
        .tempdir_in("/tmp")
        .unwrap();
    let (_peer, addr) = peer(server_dir.path(), TOKEN);
    let tap = Tap::new(addr);
    let remote = HttpRemote::new(&tap.url, TOKEN).unwrap();
    remote
        .create_vault(&fixture().header.to_json().unwrap())
        .unwrap();
    let w = writer(&remote);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let files = [("log.txt", 40, true), ("noise.bin", 41, false)];
    for (name, seed, as_text) in files {
        generate(&src.path().join(name), seed, size, as_text);
    }
    let source = 2 * size;
    let raw = 2 * (size + count * OVERHEAD);
    let baseline_rss = peak_rss();
    // One measured import. Stats requests stay outside the counted interval.
    let phase = |label: &str, options: &ImportOptions| {
        let before = remote.stats().unwrap();
        let (up, down) = (tap.sent(), tap.received());
        let report = w.import(src.path(), state.path(), options, |_| {}).unwrap();
        let (up, down) = (tap.sent() - up, tap.received() - down);
        assert!(report.is_success(), "{label}: {report:?}");
        let after = remote.stats().unwrap();
        let blobs = after.blob_bytes - before.blob_bytes;
        let logs = after.log_bytes - before.log_bytes;
        println!(
            "WRITERQUAL wire phase={label} source_bytes={source} imported={} unchanged={} blob_count={} blob_bytes={blobs} log_bytes={logs} TCP_up={up} TCP_down={down} framing={} up_ratio={:.4}%",
            report.imported_files,
            report.unchanged_files,
            after.blob_count - before.blob_count,
            up - blobs - logs,
            up as f64 / source as f64 * 100.0
        );
        assert!(up >= blobs + logs, "{label}: stored more than was sent");
        (report, blobs, up, after.blob_count - before.blob_count)
    };
    let restore_all = |expect_flagged: u64| {
        let (up, down) = (tap.sent(), tap.received());
        let mut stored = 0;
        for (name, _, as_text) in files {
            let (flagged, bytes) = restore(&remote, &latest(&remote, name), &src.path().join(name));
            assert_eq!(flagged, if as_text { expect_flagged } else { 0 }, "{name}");
            stored += bytes;
        }
        println!(
            "WRITERQUAL wire phase=restore restored_bytes={source} blob_bytes={stored} TCP_up={} TCP_down={}",
            tap.sent() - up,
            tap.received() - down
        );
        stored
    };

    // The pinned server admits two concurrent uploads per credential (see the busy probe below).
    let on = ImportOptions { jobs: 2, ..opts() };
    let (report, first, first_up, blobs) = phase("initial", &on);
    assert_eq!((report.imported_files, blobs), (2, 2 * count));
    // Noise is stored raw to the byte; text keeps a real saving.
    let text_stored = first - (size + count * OVERHEAD);
    assert!((text_stored - count * OVERHEAD) * 10 < size * 9);
    assert!(first_up < raw, "compression saved wire bytes");
    assert_eq!(restore_all(count), first);

    let (report, bytes, up, blobs) = phase("unchanged", &on);
    assert_eq!((report.imported_files, report.unchanged_files), (0, 2));
    assert_eq!((bytes, blobs), (0, 0));
    assert!(
        up * 10_000 < source,
        "an unchanged import is a wire no-op: {up}"
    );

    // 1% of each file, in place, inside one chunk.
    let edit = size / 100;
    let at = (count / 2) * u64::from(chunk) + 4096;
    for (name, seed, as_text) in files {
        overwrite(&src.path().join(name), seed + 100, at, edit, as_text);
    }
    let old: Vec<_> = files.map(|f| latest(&remote, f.0)).into();
    let (report, bytes, up, blobs) = phase("edit-1pct", &on);
    assert_eq!((report.imported_files, blobs), (2, 2 * count));
    for (f, old) in files.iter().zip(&old) {
        let new = latest(&remote, f.0);
        assert_ne!(new.file_key, old.file_key);
        assert!((0..count).all(|i| new.chunk_id(i) != old.chunk_id(i)));
    }
    // No delta in CLI import: the edit costs a whole new encoding of both files.
    assert!(up > bytes && bytes * 100 > first * 99 && bytes * 99 < first * 100);
    assert_eq!(restore_all(count), bytes);

    let off = ImportOptions {
        compression: false,
        to: "/raw".into(),
        ..on.clone()
    };
    let (report, bytes, up, _) = phase("compression-off", &off);
    assert_eq!(report.imported_files, 2);
    assert_eq!(bytes, raw, "raw control is exact");
    assert!(
        up > raw && (up - raw) * 1000 < raw,
        "framing under 0.1%: {up}"
    );
    assert_eq!(restore_all(0), raw);

    let peak = peak_rss();
    println!(
        "WRITERQUAL rss file_mib={mib} chunk={chunk} baseline_peak={baseline_rss} final_peak={peak} growth={}",
        peak - baseline_rss
    );
    // 16 MiB plaintext window plus its Zstd, ciphertext and transport copies; never the file.
    assert!(peak < 160 << 20, "peak RSS {peak}");
    assert!(peak < size / 2 || mib < 320);
}
