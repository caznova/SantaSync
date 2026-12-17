//! `reclaim`: the server's internal superseded-damage reclaim, driven only
//! through its supported route, under concurrent upload and read load.
//!
//! Internal reclaim is NOT GC-candidate compaction. The only bytes the server
//! may drop are committed records it recorded as damaged itself and that a
//! later verified record for the same id has superseded (a single `PUT`
//! repair). This scenario therefore makes such bytes the only way a client
//! can: it flips one payload byte of a committed record in the disposable
//! store (the fault), then `PUT`s the same id, which the server finds
//! mismatching, records in its damage ledger and repairs. Once superseded
//! bytes exceed 30% of the segment, the fence after the crossing `PUT` runs
//! the policy. Nothing else is injected; no GC plan, mark or sweep is used.
//!
//! During the rewrite, background writers keep
//! uploading small batches and readers keep fetching byte-checked objects;
//! the harness timestamps the rewrite window from the store's own files
//! (reservation row for the target appears, target segment appears,
//! committed row becomes `0`) and attributes every request that overlapped
//! it. The `PUT` that crosses the threshold is timed on its own (Gate 11:
//! it used to pay for the whole rewrite inside its fence), alongside the
//! repair `PUT`s before the crossing and the uploads beside the rewrite.
//! Afterwards every object is re-read, the pack bytes must equal exactly the
//! live records (the superseded bytes are gone), the ledger must be empty,
//! and scrub, offline verify and a restart must be clean.
use super::*;
use std::os::unix::fs::FileExt;

pub struct ReclaimCfg {
    pub seed: u64,
    pub objects: u64,
    pub sizes: (u32, u32),
    pub bg_writers: u64,
    pub bg_readers: u64,
    pub bg_batch: u64,
    pub bg_interval_ms: u64,
    /// Background single-`PUT` writers, one new object per request. A single
    /// `PUT` is published through its shard's queue, so a rewrite that ran
    /// inline on the triggering `PUT`'s queue (before the policy moved to
    /// the store's maintenance thread) held every later `PUT` of that one
    /// shard for its whole duration; these writers are what sees that.
    pub bg_put_writers: u64,
    pub bg_put_interval_ms: u64,
    /// One single-`PUT` writer aimed, once the crossing `PUT` is known, at
    /// its shard: the requests a rewrite inline on that shard's queue held
    /// for its whole duration. Random writers hit that shard by chance
    /// (1/256 each); this one makes the mechanism deterministic.
    pub bg_put_probe: bool,
    pub max_stall_ms: f64,
}

/// Background object sizes: small, so background bytes barely move the
/// superseded share while the rewrite is being approached.
const BG_SIZES: (u32, u32) = (16, 1024);

/// Stream of background writer `w`, batch `n`.
fn bg_stream(w: u64, n: u64) -> u32 {
    (1 + w as u32) * 1_000_000 + n as u32
}

/// Stream of background single-`PUT` writer `w`, object `n`: distinct from
/// every batch writer's.
fn bg_put_stream(w: u64, n: u64) -> u32 {
    bg_stream(1000 + w, n)
}

/// The first background object from stream `2000 + from` on whose id lands
/// in `shard`, with the cursor just past it: the next search starts there,
/// so successive probe objects are distinct.
fn probe_object(bg: &Fixture, shard: u8, from: u64) -> (u64, u32, Vec<u8>) {
    (from..)
        .find_map(|k| {
            let stream = bg_put_stream(2000, k);
            let bytes = bg.bytes(stream, 0);
            (blake3::hash(&bytes).as_bytes()[0] == shard).then_some((k + 1, stream, bytes))
        })
        .expect("a payload for every shard")
}

fn put_one(c: &mut http::Conn, bytes: &[u8], created: u16) -> Result<()> {
    let id = hex::encode(blake3::hash(bytes).as_bytes());
    c.request(
        "PUT",
        &format!("/v1/blobs/{id}"),
        Some("application/octet-stream"),
        bytes,
        &[],
    )?
    .expect(created)?;
    Ok(())
}

#[derive(Clone, Copy)]
struct Sample {
    /// Request start, seconds since the load clock started.
    start: f64,
    latency: f64,
    ok: bool,
    write: bool,
    /// A batch writer's request (false: a single `PUT` writer or a reader).
    batch: bool,
}

#[derive(Default)]
struct Window {
    /// First time the committed boundary carries a row for the target number
    /// (the reclaim's reservation, published before its first byte).
    reserved: Option<f64>,
    /// First time a segment numbered above every committed row exists.
    started: Option<f64>,
    /// First time the committed row of segment 0 reads `0`.
    retired: Option<f64>,
    /// First time `00000000.pack` is gone.
    removed: Option<f64>,
}

impl Window {
    /// The rewrite's first durable effect.
    fn start(&self) -> Option<f64> {
        self.reserved.or(self.started)
    }
}

fn segment_path(data: &Path, n: u32) -> PathBuf {
    data.join("packs").join(format!("{n:08}.pack"))
}

/// Payload offset of every committed record of segment 0, by id.
fn record_offsets(data: &Path, boundary: u64) -> Result<BTreeMap<[u8; 32], (u64, u64)>> {
    let file = std::fs::File::open(segment_path(data, 0))?;
    let mut out = BTreeMap::new();
    let mut offset = 0u64;
    let mut header = [0u8; 40];
    while offset < boundary {
        file.read_exact_at(&mut header, offset)?;
        ensure!(&header[..4] == b"S4PK", "segment 0 record at {offset}");
        let id: [u8; 32] = header[4..36].try_into().expect("32");
        let len = u64::from(u32::from_be_bytes(header[36..40].try_into().expect("4")));
        out.insert(id, (offset + 40, len));
        offset += len + PACK_RECORD_OVERHEAD;
    }
    ensure!(offset == boundary, "segment 0 boundary is not a record end");
    Ok(out)
}

/// The fault: flip the first payload byte of one committed record.
fn flip(data: &Path, payload_offset: u64) -> Result<()> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(segment_path(data, 0))?;
    let mut b = [0u8; 1];
    file.read_exact_at(&mut b, payload_offset)?;
    file.write_all_at(&[b[0] ^ 0xff], payload_offset)?;
    Ok(())
}

fn damaged_rows(data: &Path) -> Result<u64> {
    let text = match std::fs::read_to_string(data.join("packs/damaged")) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    count_damaged_rows(&text)
}

/// Rows of a pack damage ledger. Legacy `ssync-pack-damaged 1` holds one
/// trailing `checksum` line; `ssync-pack-damaged 2` holds one `checksum`
/// line per appended block, so every non-`checksum` line after the header
/// is a row (stopping at the first `checksum` line would undercount a
/// multi-block ledger). Structural validity is the server's job (`verify`);
/// this only refuses an unknown header so a foreign file never reads as 0.
fn count_damaged_rows(text: &str) -> Result<u64> {
    let mut lines = text.lines();
    match lines.next() {
        None => return Ok(0),
        Some("ssync-pack-damaged 1" | "ssync-pack-damaged 2") => {}
        Some(other) => anyhow::bail!("unsupported pack damage ledger header {other:?}"),
    }
    Ok(lines.filter(|l| !l.starts_with("checksum ")).count() as u64)
}

fn upload(c: &mut http::Conn, frames: &[Vec<u8>]) -> Result<()> {
    let mut body = Vec::new();
    for f in frames {
        push_frame(&mut body, f);
    }
    let v = c
        .request("POST", "/v1/blobs/batch", Some(BATCH_TYPE), &body, &[])?
        .expect(200)?
        .json()?;
    let n = v["created"].as_u64().unwrap_or(0) + v["existing"].as_u64().unwrap_or(0);
    ensure!(
        n == frames.len() as u64,
        "batch counted {n} of {}",
        frames.len()
    );
    Ok(())
}

fn summarize(samples: &[Sample], keep: impl Fn(&Sample) -> bool) -> Value {
    let mut lat: Vec<f64> = samples
        .iter()
        .filter(|s| keep(s))
        .map(|s| s.latency)
        .collect();
    lat.sort_by(f64::total_cmp);
    percentiles(&lat)
}

pub fn reclaim(bin: &Path, work: &Path, gates: &mut Gates, cfg: ReclaimCfg) -> Result<Value> {
    ensure!(cfg.objects > 0, "--objects must be positive");
    ensure!(
        u64::from(cfg.sizes.1) < MICRO_BLOB,
        "max size must stay below the 64 KiB packed threshold"
    );
    let fx = Fixture::new(cfg.seed, cfg.sizes.0..=cfg.sizes.1);
    let bg = Fixture::new(cfg.seed, BG_SIZES.0..=BG_SIZES.1);
    let lens: Vec<u64> = (0..cfg.objects).map(|i| u64::from(fx.len(0, i))).collect();
    let seed_records: u64 = lens.iter().map(|l| l + PACK_RECORD_OVERHEAD).sum();
    // Either everything fits before the copy, or the seed exactly fills
    // segment zero so repairs start a second segment before background load.
    ensure!(
        seed_records == SEGMENT_BYTES || seed_records * 7 / 4 + (32 << 20) < SEGMENT_BYTES,
        "fixture too large for one segment ({seed_records} record bytes)"
    );

    let mut srv = Server::new(bin, work)?;
    let addr = srv.start()?;

    // ---- seed segment 0
    let t = Instant::now();
    let next = AtomicU64::new(0);
    let seed_fail = Mutex::new(Vec::<String>::new());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let mut c = http::Conn::new(addr, USER_TOKEN, TIMEOUT);
                loop {
                    let start = next.fetch_add(256, Ordering::Relaxed);
                    if start >= cfg.objects {
                        return;
                    }
                    let end = (start + 256).min(cfg.objects);
                    let frames: Vec<Vec<u8>> = (start..end).map(|i| fx.bytes(0, i)).collect();
                    if let Err(e) = upload(&mut c, &frames) {
                        seed_fail
                            .lock()
                            .unwrap()
                            .push(format!("[{start},{end}): {e:#}"));
                    }
                }
            });
        }
    });
    let seed_fail = seed_fail.into_inner().unwrap();
    let seed_secs = t.elapsed().as_secs_f64();
    let rows = committed_rows(&srv.data)?;
    gates.add(
        "reclaim.seeded",
        Gate::of(seed_fail.is_empty() && rows.len() == 1 && rows.get(&0) == Some(&seed_records)),
        true,
        format!(
            "{} objects, segment 0 committed {:?} vs {seed_records}, failures {:?}",
            cfg.objects,
            rows.get(&0),
            seed_fail.iter().take(3).collect::<Vec<_>>()
        ),
    );
    ensure!(seed_fail.is_empty() && rows.len() == 1, "seeding failed");

    // ---- repair candidates: largest seeded records first
    let offsets = record_offsets(&srv.data, seed_records)?;
    let mut order: Vec<u64> = (0..cfg.objects).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(lens[i as usize]));
    // Readers only ever fetch the smallest half, which repairs (largest
    // first) never reach: a reader can see no record between its injected
    // fault and its repair.
    let readable: Vec<u64> = order[order.len() / 2..].to_vec();
    let repair_limit = order.len() / 2;
    let mut order = order.into_iter().take(repair_limit);
    let mut superseded = 0u64;
    let mut repaired = Vec::<u64>::new();
    let mut repair_fail = Vec::<String>::new();
    let mut admin = http::Conn::new(addr, USER_TOKEN, TIMEOUT);
    let data = srv.data.clone();
    let repair = |admin: &mut http::Conn, i: u64| -> Result<u64> {
        let bytes = fx.bytes(0, i);
        let id = *blake3::hash(&bytes).as_bytes();
        let (payload, len) = offsets[&id];
        ensure!(len == bytes.len() as u64, "offset map length");
        flip(&data, payload)?;
        admin
            .request(
                "PUT",
                &format!("/v1/blobs/{}", hex::encode(id)),
                Some("application/octet-stream"),
                &bytes,
                &[],
            )?
            .expect(200)?;
        Ok(len + PACK_RECORD_OVERHEAD)
    };
    // Superseded share of segment 0 after one more repair of `extent`.
    let share_after = |superseded: u64, extent: u64| -> Result<f64> {
        let c = committed_rows(&data)?.get(&0).copied().unwrap_or(0);
        Ok((superseded + extent) as f64 / (c + extent).min(SEGMENT_BYTES) as f64)
    };

    // ---- phase B: approach the threshold without crossing it (no load)
    let t = Instant::now();
    let mut pending = None;
    // Every repair `PUT`, seconds: the baseline the trigger is held to.
    let mut repair_latencies = Vec::<f64>::new();
    for i in order.by_ref() {
        let extent = lens[i as usize] + PACK_RECORD_OVERHEAD;
        if share_after(superseded, extent)? > 0.295 {
            pending = Some(i);
            break;
        }
        let begun = Instant::now();
        match repair(&mut admin, i) {
            Ok(extent) => {
                superseded += extent;
                repaired.push(i);
                repair_latencies.push(begun.elapsed().as_secs_f64());
            }
            Err(e) => {
                repair_fail.push(format!("object {i}: {e:#}"));
                break;
            }
        }
    }
    let approach_secs = t.elapsed().as_secs_f64();
    let approach_repairs = repair_latencies.len();
    let approach_max = repair_latencies.iter().copied().fold(0.0f64, f64::max);
    let before_rows = committed_rows(&srv.data)?;
    let before_layout = layout(&srv.data)?;
    ensure!(
        repair_fail.is_empty() && before_rows.get(&0).is_some_and(|n| *n > 0),
        "approach failed: {repair_fail:?} rows {before_rows:?}"
    );
    println!(
        "approach: {} repairs, superseded {superseded} of {:?} in {approach_secs:.1}s, slowest repair {:.1} ms",
        approach_repairs,
        before_rows.get(&0),
        approach_max * 1000.0
    );

    // ---- phase C: background load, cross the threshold, time the rewrite
    let stop = AtomicBool::new(false);
    let samples = Mutex::new(Vec::<Sample>::new());
    let bg_written = Mutex::new(Vec::<(u32, u64)>::new());
    let bad_reads = AtomicU64::new(0);
    let window = Mutex::new(Window::default());
    // First failures of the probe writer, for the report.
    let probe_fail = Mutex::new(Vec::<String>::new());
    // The `PUT` that crosses the threshold: its latency and when it ended,
    // and (for the probe writer) the shard it lands in, published before it
    // is sent.
    let trigger = Mutex::new(None::<(f64, f64)>);
    let probe_shard = Mutex::new(None::<u8>);
    let clock = Instant::now();
    let target_number = before_rows.keys().max().unwrap() + 1;
    std::thread::scope(|s| -> Result<()> {
        // Watcher: the store's own files mark the window.
        s.spawn(|| {
            let target = segment_path(&srv.data, target_number);
            let old = segment_path(&srv.data, 0);
            while !stop.load(Ordering::Acquire) {
                let now = clock.elapsed().as_secs_f64();
                let mut w = window.lock().unwrap();
                if w.reserved.is_none()
                    && committed_rows(&srv.data).is_ok_and(|r| r.contains_key(&target_number))
                {
                    w.reserved = Some(now);
                }
                if w.started.is_none() && target.exists() {
                    w.started = Some(now);
                }
                if w.retired.is_none()
                    && committed_rows(&srv.data).is_ok_and(|r| r.get(&0) == Some(&0))
                {
                    w.retired = Some(now);
                }
                if w.removed.is_none() && w.started.is_some() && !old.exists() {
                    w.removed = Some(now);
                }
                drop(w);
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        for w in 0..cfg.bg_writers {
            let (stop, samples, bg_written, bg) = (&stop, &samples, &bg_written, &bg);
            s.spawn(move || {
                let mut c = http::Conn::new(addr, USER_TOKEN, TIMEOUT);
                let mut n = 0u64;
                while !stop.load(Ordering::Acquire) {
                    let stream = bg_stream(w, n);
                    let frames: Vec<Vec<u8>> =
                        (0..cfg.bg_batch).map(|i| bg.bytes(stream, i)).collect();
                    let start = clock.elapsed().as_secs_f64();
                    let ok = upload(&mut c, &frames).is_ok();
                    let latency = clock.elapsed().as_secs_f64() - start;
                    samples.lock().unwrap().push(Sample {
                        start,
                        latency,
                        ok,
                        write: true,
                        batch: true,
                    });
                    if ok {
                        bg_written.lock().unwrap().push((stream, cfg.bg_batch));
                    }
                    n += 1;
                    std::thread::sleep(Duration::from_millis(cfg.bg_interval_ms));
                }
            });
        }
        if cfg.bg_put_probe {
            let (stop, samples, bg_written, bg, probe_shard, probe_fail) =
                (&stop, &samples, &bg_written, &bg, &probe_shard, &probe_fail);
            s.spawn(move || {
                let mut c = http::Conn::new(addr, USER_TOKEN, TIMEOUT);
                // Stream cursor: every object this writer sends is new.
                let mut next = 0u64;
                let mut sent = 0u64;
                while !stop.load(Ordering::Acquire) {
                    let (stream, bytes) = match *probe_shard.lock().unwrap() {
                        Some(shard) => {
                            let (after, stream, bytes) = probe_object(bg, shard, next);
                            next = after;
                            (stream, bytes)
                        }
                        None => {
                            let stream = bg_put_stream(2000, next);
                            next += 1;
                            (stream, bg.bytes(stream, 0))
                        }
                    };
                    let start = clock.elapsed().as_secs_f64();
                    let result = put_one(&mut c, &bytes, 201);
                    if let Err(e) = &result
                        && probe_fail.lock().unwrap().len() < 5
                    {
                        probe_fail.lock().unwrap().push(format!(
                            "stream {stream} sent {sent} len {}: {e:#}",
                            bytes.len()
                        ));
                    }
                    sent += 1;
                    let ok = result.is_ok();
                    let latency = clock.elapsed().as_secs_f64() - start;
                    samples.lock().unwrap().push(Sample {
                        start,
                        latency,
                        ok,
                        write: true,
                        batch: false,
                    });
                    if ok {
                        bg_written.lock().unwrap().push((stream, 1));
                    }
                    std::thread::sleep(Duration::from_millis(cfg.bg_put_interval_ms));
                }
            });
        }
        for w in 0..cfg.bg_put_writers {
            let (stop, samples, bg_written, bg) = (&stop, &samples, &bg_written, &bg);
            s.spawn(move || {
                let mut c = http::Conn::new(addr, USER_TOKEN, TIMEOUT);
                let mut n = 0u64;
                while !stop.load(Ordering::Acquire) {
                    let stream = bg_put_stream(w, n);
                    let bytes = bg.bytes(stream, 0);
                    let start = clock.elapsed().as_secs_f64();
                    let ok = put_one(&mut c, &bytes, 201).is_ok();
                    let latency = clock.elapsed().as_secs_f64() - start;
                    samples.lock().unwrap().push(Sample {
                        start,
                        latency,
                        ok,
                        write: true,
                        batch: false,
                    });
                    if ok {
                        bg_written.lock().unwrap().push((stream, 1));
                    }
                    n += 1;
                    std::thread::sleep(Duration::from_millis(cfg.bg_put_interval_ms));
                }
            });
        }
        for r in 0..cfg.bg_readers {
            let (stop, samples, bad_reads, fx, readable) =
                (&stop, &samples, &bad_reads, &fx, &readable);
            s.spawn(move || {
                let mut c = http::Conn::new(addr, USER_TOKEN, TIMEOUT);
                let mut k = r * 7919;
                while !stop.load(Ordering::Acquire) {
                    let pick: Vec<u64> = (0..32)
                        .map(|j| readable[((k + j * 131) % readable.len() as u64) as usize])
                        .collect();
                    k += 32 * 131 + 1;
                    let want: Vec<Vec<u8>> = pick.iter().map(|&i| fx.bytes(0, i)).collect();
                    let ids: Vec<[u8; 32]> =
                        want.iter().map(|b| *blake3::hash(b).as_bytes()).collect();
                    let start = clock.elapsed().as_secs_f64();
                    let got = fetch_ids(&mut c, &ids);
                    let latency = clock.elapsed().as_secs_f64() - start;
                    let ok = got.is_ok_and(|frames| {
                        frames.len() == want.len()
                            && frames.iter().zip(&want).all(|(f, w)| f.0 == 0 && &f.2 == w)
                    });
                    if !ok {
                        bad_reads.fetch_add(1, Ordering::Relaxed);
                    }
                    samples.lock().unwrap().push(Sample {
                        start,
                        latency,
                        ok,
                        write: false,
                        batch: false,
                    });
                    std::thread::sleep(Duration::from_millis(cfg.bg_interval_ms));
                }
            });
        }
        let result = (|| -> Result<()> {
            // Baseline under load before the rewrite.
            std::thread::sleep(Duration::from_secs(3));
            // No writer pause or fault-free trigger. Never inject another
            // fault once the copy starts.
            for i in pending.into_iter().chain(order) {
                if segment_path(&data, target_number).exists() {
                    break;
                }
                let extent = lens[i as usize] + PACK_RECORD_OVERHEAD;
                if share_after(superseded, extent)? > 0.30 {
                    // This one crosses: tell the probe writer its shard first.
                    *probe_shard.lock().unwrap() =
                        Some(blake3::hash(&fx.bytes(0, i)).as_bytes()[0]);
                }
                let begun = clock.elapsed().as_secs_f64();
                let extent = repair(&mut admin, i)?;
                superseded += extent;
                repaired.push(i);
                let ended = clock.elapsed().as_secs_f64();
                *trigger.lock().unwrap() = Some((begun, ended));
                if share_after(superseded, 0)? > 0.30 {
                    break;
                }
            }
            let deadline = Instant::now() + Duration::from_secs(300);
            while window.lock().unwrap().removed.is_none() {
                ensure!(Instant::now() < deadline, "reclaim did not finish in 300 s");
                std::thread::sleep(Duration::from_millis(5));
            }
            // Load after the rewrite.
            std::thread::sleep(Duration::from_secs(3));
            Ok(())
        })();
        stop.store(true, Ordering::Release);
        result
    })?;
    let samples = samples.into_inner().unwrap();
    let bg_written = bg_written.into_inner().unwrap();
    let w = window.into_inner().unwrap();
    let (ws, we) = (w.start().unwrap_or(f64::MAX), w.removed.unwrap_or(f64::MAX));
    let overlaps = |s: &Sample| s.start < we && s.start + s.latency > ws;
    let failed_writes = samples.iter().filter(|s| s.write && !s.ok).count();
    let max_write_during = samples
        .iter()
        .filter(|s| s.write && overlaps(s))
        .map(|s| s.latency)
        .fold(0.0, f64::max);
    // The crossing `PUT`: acknowledged before the rewrite is done, and held
    // to the stall bound and to the repairs before the crossing, not to the
    // rewrite's duration.
    let (trigger_start, trigger_end, trigger_latency) = trigger
        .into_inner()
        .unwrap()
        .map_or((f64::MAX, f64::MAX, f64::MAX), |(b, e)| (b, e, e - b));
    let trigger_overlaps = trigger_start < we && trigger_end > ws;
    let trigger_before_copy = trigger_end <= ws;
    let repair_ceiling = approach_max * 1000.0 * 3.0 + 50.0;
    // `percentiles` expects sorted samples, unlike the chronological repairs.
    repair_latencies.sort_by(f64::total_cmp);
    let load = json!({
        "writers": cfg.bg_writers,
        "readers": cfg.bg_readers,
        "batch_frames": cfg.bg_batch,
        "interval_ms": cfg.bg_interval_ms,
        "put_writers": cfg.bg_put_writers,
        "put_probe": cfg.bg_put_probe,
        "put_interval_ms": cfg.bg_put_interval_ms,
        "write_requests": samples.iter().filter(|s| s.write).count(),
        "read_requests": samples.iter().filter(|s| !s.write).count(),
        "write_latency_before": summarize(&samples, |s| s.write && s.start + s.latency <= ws),
        "write_latency_during": summarize(&samples, |s| s.write && overlaps(s)),
        "write_latency_after": summarize(&samples, |s| s.write && s.start >= we),
        "read_latency_before": summarize(&samples, |s| !s.write && s.start + s.latency <= ws),
        "read_latency_during": summarize(&samples, |s| !s.write && overlaps(s)),
        "read_latency_after": summarize(&samples, |s| !s.write && s.start >= we),
        "max_write_latency_during_seconds": max_write_during,
        // By writer kind, so a stall can be attributed to the shard queue a
        // rewrite ran inline on rather than guessed from the aggregate.
        "batch_latency_during": summarize(&samples, |s| s.batch && overlaps(s)),
        "put_latency_during": summarize(&samples, |s| s.write && !s.batch && overlaps(s)),
        "max_batch_latency_during_seconds": samples.iter().filter(|s| s.batch && overlaps(s)).map(|s| s.latency).fold(0.0, f64::max),
        "max_put_latency_during_seconds": samples.iter().filter(|s| s.write && !s.batch && overlaps(s)).map(|s| s.latency).fold(0.0, f64::max),
        "trigger_put": {
            "latency_seconds": trigger_latency,
            "overlapped_rewrite": trigger_overlaps,
            "replied_before_copy_started": trigger_before_copy,
            "slowest_repair_before_crossing_seconds": approach_max,
            "reply_to_copy_start_seconds": ws - trigger_end,
            "repairs_before_crossing": approach_repairs,
            "repair_latency_before_crossing": percentiles(&repair_latencies),
        },
    });
    let log = std::fs::read_to_string(&srv.log).unwrap_or_default();
    let rewritten = log
        .lines()
        .filter(|l| {
            l.starts_with(&format!(
                "pack reclaim: segment 0 rewritten into {target_number} ("
            ))
        })
        .count();
    let deferred: Vec<&str> = log
        .lines()
        .filter(|l| l.starts_with("pack reclaim"))
        .collect();
    let deferred_n = deferred
        .iter()
        .filter(|l| l.starts_with("pack reclaim deferred"))
        .count();
    gates.add(
        "reclaim.repairs_acknowledged",
        Gate::of(repair_fail.is_empty()),
        true,
        format!("{} repair PUTs acknowledged", repaired.len()),
    );
    gates.add(
        "reclaim.rewrite_completed",
        Gate::of(w.started.is_some() && w.retired.is_some() && w.removed.is_some() && rewritten == 1),
        true,
        format!(
            "window started {:?} retired {:?} removed {:?} (s on load clock); rewritten log lines {rewritten}, deferred {deferred_n}",
            w.started, w.retired, w.removed
        ),
    );
    gates.add(
        "reclaim.load_acknowledged",
        Gate::of(failed_writes == 0 && bad_reads.load(Ordering::Relaxed) == 0),
        true,
        format!(
            "{failed_writes} failed background uploads, {} failed or inexact background reads; probe failures {:?}",
            bad_reads.load(Ordering::Relaxed),
            probe_fail.into_inner().unwrap()
        ),
    );
    gates.add(
        "reclaim.upload_stall",
        Gate::of(samples.iter().any(|s| s.write && overlaps(s)) && max_write_during * 1000.0 <= cfg.max_stall_ms),
        false,
        format!(
            "max upload latency overlapping the rewrite {:.1} ms vs bound {:.0} ms (rewrite {:.1} ms)",
            max_write_during * 1000.0,
            cfg.max_stall_ms,
            (we - ws) * 1000.0
        ),
    );
    gates.add(
        "reclaim.trigger_not_billed_for_rewrite",
        Gate::of(
            trigger_latency < f64::MAX
                && trigger_latency * 1000.0 <= cfg.max_stall_ms
                && trigger_latency * 1000.0 <= repair_ceiling
        ),
        false,
        format!(
            "crossing PUT {:.1} ms vs bounds {:.0} / {:.0} ms (slowest repair before crossing {:.1} ms, {} of them; rewrite {:.1} ms; reply {:.1} ms {} the copy started)",
            trigger_latency * 1000.0,
            cfg.max_stall_ms,
            repair_ceiling,
            approach_max * 1000.0,
            approach_repairs,
            (we - ws) * 1000.0,
            (ws - trigger_end).abs() * 1000.0,
            if trigger_before_copy { "before" } else { "after" }
        ),
    );

    // ---- after: exact contents, exact bytes, empty ledger
    let mut bg_payload = 0u64;
    let mut bg_records = 0u64;
    let mut bg_ids = Vec::new();
    let mut bg_want = Vec::new();
    for &(stream, n) in &bg_written {
        for i in 0..n {
            let b = bg.bytes(stream, i);
            bg_payload += b.len() as u64;
            bg_records += b.len() as u64 + PACK_RECORD_OVERHEAD;
            bg_ids.push(*blake3::hash(&b).as_bytes());
            bg_want.push(b);
        }
    }
    let bg_objects = bg_ids.len() as u64;
    let seed_payload: u64 = lens.iter().sum();
    let (objects, payload) = (cfg.objects + bg_objects, seed_payload + bg_payload);
    let check_all = |addr| -> Result<(u64, Vec<String>)> {
        let (exact, _, mut bad) = fetch_verify(addr, &fx, 0, cfg.objects, 4)?;
        let mut c = http::Conn::new(addr, USER_TOKEN, TIMEOUT);
        let mut n = exact;
        for (f, want) in fetch_ids(&mut c, &bg_ids)?.iter().zip(&bg_want) {
            if f.0 == 0 && &f.2 == want {
                n += 1;
            } else {
                bad.push(format!("background {}", hex::encode(f.1)));
            }
        }
        Ok((n, bad))
    };
    let (exact, bad) = check_all(addr)?;
    let stats = admin
        .request("GET", "/v1/stats", None, &[], &[])?
        .expect(200)?
        .json()?;
    gates.add(
        "reclaim.all_exact",
        Gate::of(
            exact == objects
                && bad.is_empty()
                && stats["blob_count"] == json!(objects)
                && stats["blob_bytes"] == json!(payload),
        ),
        true,
        format!(
            "{exact}/{objects} exact; stats {}/{} vs {objects}/{payload}; first problems {:?}",
            stats["blob_count"],
            stats["blob_bytes"],
            bad.iter().take(3).collect::<Vec<_>>()
        ),
    );
    let after_rows = committed_rows(&srv.data)?;
    let after_layout = layout(&srv.data)?;
    let live_records = seed_records + bg_records;
    let ledger = damaged_rows(&srv.data)?;
    gates.add(
        "reclaim.superseded_bytes_dropped",
        Gate::of(
            after_rows.get(&0) == Some(&0)
                && after_layout["pack_bytes_logical"] == json!(live_records)
                && after_rows.values().sum::<u64>() == live_records
                && !segment_path(&srv.data, 0).exists()
                && ledger == 0,
        ),
        true,
        format!(
            "committed {after_rows:?}; pack bytes {} (before {}) = live records {live_records}; superseded {superseded}; ledger rows {ledger}",
            after_layout["pack_bytes_logical"], before_layout["pack_bytes_logical"]
        ),
    );
    let scrub = live_scrub(&srv)?;
    gates.add(
        "reclaim.scrub_clean",
        Gate::of(
            scrub["state"] == "complete"
                && scrub["problems"] == json!(0)
                && scrub["objects"].as_u64().unwrap_or(0) >= objects,
        ),
        true,
        format!(
            "state={} objects={} problems={}",
            scrub["state"], scrub["objects"], scrub["problems"]
        ),
    );
    srv.stop()?;
    let (ok, text) = srv.offline_verify()?;
    gates.add(
        "reclaim.offline_verify",
        Gate::of(
            ok && text.contains(&format!("verified blobs={objects} bytes={payload}"))
                && text.contains("problems=0"),
        ),
        true,
        text.trim().to_owned(),
    );
    let addr = srv.start()?;
    let (exact2, bad2) = check_all(addr)?;
    srv.stop()?;
    gates.add(
        "reclaim.restart_exact",
        Gate::of(exact2 == objects && bad2.is_empty()),
        true,
        format!("{exact2}/{objects} exact after restart"),
    );
    Ok(json!({
        "name": "reclaim",
        "note": "Internal superseded-damage reclaim via PUT repair after an injected single-byte fault; not GC-candidate compaction (v1 sweep stays 409 sweep_disabled).",
        "fixture": {"objects": cfg.objects, "size_range": [cfg.sizes.0, cfg.sizes.1], "seed_record_bytes": seed_records, "background_size_range": [BG_SIZES.0, BG_SIZES.1], "background_put_writers": cfg.bg_put_writers, "background_batch_writers": cfg.bg_writers},
        "seed_seconds": seed_secs,
        "approach_seconds": approach_secs,
        "repairs": repaired.len(),
        "superseded_bytes": superseded,
        "committed_before": before_rows,
        "committed_after": after_rows,
        "layout_before": before_layout,
        "layout_after": after_layout,
        "window_seconds": {"reserved": w.reserved, "started": w.started, "retired": w.retired, "removed": w.removed},
        "load": load,
        "background_objects": bg_objects,
        "scrub": scrub,
        "server_log_rewritten": rewritten,
        "server_log_reclaim_lines": deferred,
    }))
}

#[cfg(test)]
mod tests {
    use super::count_damaged_rows;

    const SUM: &str = "checksum 0000000000000000000000000000000000000000000000000000000000000000";

    fn row(n: u32) -> String {
        format!("0 {} 25 {}", 41 + n * 100, "ab".repeat(32))
    }

    #[test]
    fn empty_ledger_has_no_rows() {
        assert_eq!(count_damaged_rows("").unwrap(), 0);
        assert_eq!(count_damaged_rows("ssync-pack-damaged 2\n").unwrap(), 0);
    }

    #[test]
    fn legacy_single_checksum_ledger_counts_every_row() {
        let text = format!("ssync-pack-damaged 1\n{}\n{}\n{SUM}\n", row(0), row(1));
        assert_eq!(count_damaged_rows(&text).unwrap(), 2);
    }

    #[test]
    fn multi_block_v2_ledger_counts_rows_in_every_block() {
        // Three appended one-row blocks plus one two-row block: the old
        // take_while(!checksum) counted only the first block (1).
        let mut text = String::from("ssync-pack-damaged 2\n");
        for n in 0..3 {
            text.push_str(&format!("{}\n{SUM}\n", row(n)));
        }
        text.push_str(&format!("{}\n{}\n{SUM}\n", row(3), row(4)));
        assert_eq!(count_damaged_rows(&text).unwrap(), 5);
    }

    #[test]
    fn unknown_header_is_refused() {
        assert!(count_damaged_rows("garbage\n0 41 25 ab\n").is_err());
    }
}
