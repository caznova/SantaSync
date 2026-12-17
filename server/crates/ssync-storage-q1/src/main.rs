#![forbid(unsafe_code)]
//! Server-only P3-S4 / Q1 storage qualification harness.
//!
//! Drives a disposable `ssync-server` subprocess on loopback with
//! deterministic synthetic opaque objects and records raw, replayable
//! evidence: attempted versus acknowledged throughput, verified ID/byte
//! totals, pack count and rotation, process-kill restart integrity, packed
//! scrub, offline verify, GC plan reporting and physical space accounting.
//!
//! It never deletes stored data, never enables sweep, and writes only below
//! the `--work` directory it is given (which must not exist). These are
//! isolated server metrics, not end-to-end LAN client numbers.

mod fixture;
mod http;
mod reclaim;
mod server;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use fixture::{
    FRAME_HEADER, Fetched, Fixture, MICRO_BLOB, PACK_RECORD_OVERHEAD, SEGMENT_BYTES,
    greedy_segments, parse_fetch, push_frame,
};
use serde_json::{Value, json};
use server::{GC_TOKEN, Server, USER_TOKEN};
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const BATCH_TYPE: &str = "application/vnd.ssync.blob-batch";
const TIMEOUT: Duration = Duration::from_secs(600);
const FETCH_IDS: usize = 256;
const MISSING_IDS: usize = 10_000;
const MARK_IDS: usize = 4096;

#[derive(Parser)]
#[command(about = "Server-only S4/Q1 storage qualification (synthetic, loopback, disposable)")]
struct Args {
    /// Path to the exact ssync-server binary under test.
    #[arg(long)]
    server: PathBuf,
    /// New private work directory (must not exist). Data lives in `work/data`.
    #[arg(long)]
    work: PathBuf,
    /// JSON report output path (outside `--work` is recommended).
    #[arg(long)]
    report: PathBuf,
    /// Fixture seed; every object is regenerated from it for verification.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    #[command(subcommand)]
    scenario: Scenario,
}

#[derive(Subcommand)]
enum Scenario {
    /// N-object ingest, rotation, read-back, scrub, verify, GC report, space.
    Scale {
        #[arg(long, default_value_t = 100_000)]
        objects: u64,
        /// At least 16 so distinct objects cannot share content (ids).
        #[arg(long, default_value_t = 16)]
        min_bytes: u32,
        #[arg(long, default_value_t = 8192)]
        max_bytes: u32,
        /// Frames per `blobs/batch` request; 0 uses single `PUT`s.
        #[arg(long, default_value_t = 1024)]
        batch: u64,
        #[arg(long, default_value_t = 8)]
        concurrency: u64,
        /// Throughput gate: acknowledged objects/second.
        #[arg(long, default_value_t = 5000.0)]
        target_per_sec: f64,
        /// Maximum packfiles allowed for this fixture.
        #[arg(long, default_value_t = 2)]
        max_packs: u32,
        /// Objects left unmarked in the GC plan (reported, never deleted).
        #[arg(long, default_value_t = 3)]
        gc_unmarked: u64,
    },
    /// Repeated SIGKILL of the server during concurrent batch uploads.
    Crash {
        #[arg(long, default_value_t = 12)]
        rounds: u32,
        #[arg(long, default_value_t = 64)]
        batch: u64,
        #[arg(long, default_value_t = 4)]
        concurrency: u64,
        /// At least 16 so distinct objects cannot share content (ids).
        #[arg(long, default_value_t = 16)]
        min_bytes: u32,
        #[arg(long, default_value_t = 16384)]
        max_bytes: u32,
        /// Kill delay is drawn per round from [0, this] milliseconds.
        #[arg(long, default_value_t = 1500)]
        max_kill_ms: u64,
    },
    /// Internal superseded-damage reclaim (supported PUT-repair route) under
    /// concurrent upload/read load. Not GC-candidate compaction.
    Reclaim {
        #[arg(long, default_value_t = 2000)]
        objects: u64,
        /// Large micro-blobs keep the number of repairs (each a full damage
        /// ledger rewrite) small while the rewrite copies ~100 MiB.
        #[arg(long, default_value_t = 32768)]
        min_bytes: u32,
        #[arg(long, default_value_t = 65535)]
        max_bytes: u32,
        #[arg(long, default_value_t = 2)]
        bg_writers: u64,
        #[arg(long, default_value_t = 2)]
        bg_readers: u64,
        /// Frames (16..=1024 bytes) per background `blobs/batch`.
        #[arg(long, default_value_t = 16)]
        bg_batch: u64,
        #[arg(long, default_value_t = 20)]
        bg_interval_ms: u64,
        /// Background single-`PUT` writers (one new object per request),
        /// the requests a rewrite inline on a shard queue held back.
        #[arg(long, default_value_t = 0)]
        bg_put_writers: u64,
        #[arg(long, default_value_t = 5)]
        bg_put_interval_ms: u64,
        /// Add one single-`PUT` writer aimed at the crossing `PUT`'s shard
        /// once it is known (the queue a rewrite inline on that shard held).
        #[arg(long, default_value_t = false)]
        bg_put_probe: bool,
        /// Qualification bound on any upload overlapping the rewrite.
        #[arg(long, default_value_t = 1000.0)]
        max_stall_ms: f64,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Gate {
    Pass,
    Fail,
    /// Required behavior is absent on this server; nothing to measure.
    NotImplemented,
}

impl Gate {
    fn of(ok: bool) -> Self {
        if ok { Self::Pass } else { Self::Fail }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::NotImplemented => "NOT_IMPLEMENTED",
        }
    }
}

#[derive(Default)]
struct Gates {
    rows: Vec<(String, Gate, bool, String)>,
}

impl Gates {
    /// `integrity` gates guard acknowledged data; the others are
    /// qualification targets (throughput, compaction).
    fn add(&mut self, name: &str, gate: Gate, integrity: bool, detail: impl Into<String>) {
        let detail = detail.into();
        println!("GATE {:<16} {name}: {detail}", gate.name());
        self.rows.push((name.to_owned(), gate, integrity, detail));
    }
    fn json(&self) -> Value {
        Value::Array(
            self.rows
                .iter()
                .map(|(n, g, i, d)| json!({"gate": n, "result": g.name(), "integrity": i, "detail": d}))
                .collect(),
        )
    }
    fn exit(&self) -> u8 {
        if self.rows.iter().any(|(_, g, i, _)| *i && *g != Gate::Pass) {
            1
        } else if self.rows.iter().any(|(_, g, _, _)| *g != Gate::Pass) {
            3
        } else {
            0
        }
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    match run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("harness error: {e:#}");
            ExitCode::from(1)
        }
    }
}

fn run(args: &Args) -> Result<u8> {
    ensure!(
        !args.work.exists(),
        "--work {} must not exist (refusing to touch existing data)",
        args.work.display()
    );
    std::fs::create_dir_all(&args.work)?;
    let work = args.work.canonicalize()?;
    let bin = args.server.canonicalize()?;
    let started = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let mut gates = Gates::default();
    let mut report = json!({
        "harness": "ssync-storage-q1",
        "harness_version": env!("CARGO_PKG_VERSION"),
        "started_unix": started,
        "server_bin": bin,
        "server_sha256": sha256(&bin),
        "seed": args.seed,
        "environment": environment(&work),
        "note": "Synthetic opaque objects; loopback HTTP/1.1; isolated server metrics, not LAN client results.",
    });
    let result = match &args.scenario {
        Scenario::Scale {
            objects,
            min_bytes,
            max_bytes,
            batch,
            concurrency,
            target_per_sec,
            max_packs,
            gc_unmarked,
        } => scale(
            &bin,
            &work,
            &mut gates,
            ScaleCfg {
                seed: args.seed,
                objects: *objects,
                sizes: (*min_bytes, *max_bytes),
                batch: *batch,
                concurrency: (*concurrency).max(1),
                target: *target_per_sec,
                max_packs: *max_packs,
                gc_unmarked: *gc_unmarked,
            },
        ),
        Scenario::Crash {
            rounds,
            batch,
            concurrency,
            min_bytes,
            max_bytes,
            max_kill_ms,
        } => crash(
            &bin,
            &work,
            &mut gates,
            CrashCfg {
                seed: args.seed,
                rounds: *rounds,
                batch: (*batch).max(1),
                concurrency: (*concurrency).max(1),
                sizes: (*min_bytes, *max_bytes),
                max_kill_ms: *max_kill_ms,
            },
        ),
        Scenario::Reclaim {
            objects,
            min_bytes,
            max_bytes,
            bg_writers,
            bg_readers,
            bg_batch,
            bg_interval_ms,
            bg_put_writers,
            bg_put_interval_ms,
            bg_put_probe,
            max_stall_ms,
        } => reclaim::reclaim(
            &bin,
            &work,
            &mut gates,
            reclaim::ReclaimCfg {
                seed: args.seed,
                objects: *objects,
                sizes: (*min_bytes, *max_bytes),
                bg_writers: (*bg_writers).max(1),
                bg_readers: *bg_readers,
                bg_batch: (*bg_batch).max(1),
                bg_interval_ms: *bg_interval_ms,
                bg_put_writers: *bg_put_writers,
                bg_put_interval_ms: *bg_put_interval_ms,
                bg_put_probe: *bg_put_probe,
                max_stall_ms: *max_stall_ms,
            },
        ),
    };
    let body = match result {
        Ok(v) => v,
        Err(e) => {
            gates.add("harness.completed", Gate::Fail, true, format!("{e:#}"));
            json!({"error": format!("{e:#}")})
        }
    };
    report["scenario"] = body;
    report["gates"] = gates.json();
    report["exit"] = json!(gates.exit());
    report["finished_unix"] = json!(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs());
    std::fs::write(&args.report, serde_json::to_vec_pretty(&report)?)?;
    println!("report: {}  exit={}", args.report.display(), gates.exit());
    Ok(gates.exit())
}

// ---------------------------------------------------------------- scale

struct ScaleCfg {
    seed: u64,
    objects: u64,
    sizes: (u32, u32),
    batch: u64,
    concurrency: u64,
    target: f64,
    max_packs: u32,
    gc_unmarked: u64,
}

fn scale(bin: &Path, work: &Path, gates: &mut Gates, cfg: ScaleCfg) -> Result<Value> {
    ensure!(cfg.objects > 0, "--objects must be positive");
    ensure!(
        u64::from(cfg.sizes.1) < MICRO_BLOB,
        "max size must stay below the 64 KiB packed threshold"
    );
    let fx = Fixture::new(cfg.seed, cfg.sizes.0..=cfg.sizes.1);
    // Precompute ID/length totals (verification oracle; excluded from timing).
    let t = Instant::now();
    let mut lens = Vec::with_capacity(cfg.objects as usize);
    let mut ids = Vec::with_capacity(cfg.objects as usize);
    for i in 0..cfg.objects {
        let b = fx.bytes(0, i);
        lens.push(b.len() as u64);
        ids.push(*blake3::hash(&b).as_bytes());
    }
    let unique: BTreeSet<[u8; 32]> = ids.iter().copied().collect();
    ensure!(
        unique.len() as u64 == cfg.objects,
        "fixture produced duplicate ids"
    );
    let payload: u64 = lens.iter().sum();
    let record_bytes: u64 = lens.iter().map(|l| l + PACK_RECORD_OVERHEAD).sum();
    let oracle_secs = t.elapsed().as_secs_f64();
    println!(
        "fixture: {} objects, {} payload bytes, sizes {}..={}, oracle {:.1}s",
        cfg.objects, payload, cfg.sizes.0, cfg.sizes.1, oracle_secs
    );

    let mut srv = Server::new(bin, work)?;
    let addr = srv.start()?;
    let before_space = df(work);
    let mut admin = http::Conn::new(addr, USER_TOKEN, TIMEOUT);

    // ---- ingest
    let next = Arc::new(AtomicU64::new(0));
    let acked = Arc::new(AtomicU64::new(0));
    let failures = Arc::new(Mutex::new(Vec::<String>::new()));
    let latencies = Arc::new(Mutex::new(Vec::<f64>::new()));
    let gen_nanos = Arc::new(AtomicU64::new(0));
    let created = Arc::new(AtomicU64::new(0));
    let per = cfg.batch.max(1);
    let wall = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..cfg.concurrency {
            let (next, acked, failures, latencies, gen_nanos, created, fx) = (
                next.clone(),
                acked.clone(),
                failures.clone(),
                latencies.clone(),
                gen_nanos.clone(),
                created.clone(),
                fx.clone(),
            );
            scope.spawn(move || {
                let mut c = http::Conn::new(addr, USER_TOKEN, TIMEOUT);
                loop {
                    let start = next.fetch_add(per, Ordering::Relaxed);
                    if start >= cfg.objects {
                        return;
                    }
                    let end = (start + per).min(cfg.objects);
                    let g = Instant::now();
                    let outcome = if cfg.batch == 0 {
                        let b = fx.bytes(0, start);
                        let id = hex::encode(blake3::hash(&b).as_bytes());
                        gen_nanos.fetch_add(g.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        let t = Instant::now();
                        let r = c.request(
                            "PUT",
                            &format!("/v1/blobs/{id}"),
                            Some("application/octet-stream"),
                            &b,
                            &[],
                        );
                        let lat = t.elapsed().as_secs_f64();
                        r.and_then(|r| {
                            if r.status == 201 {
                                created.fetch_add(1, Ordering::Relaxed);
                            }
                            ensure!(
                                r.status == 201 || r.status == 200,
                                "PUT status {}",
                                r.status
                            );
                            Ok(lat)
                        })
                    } else {
                        let mut body = Vec::new();
                        for i in start..end {
                            push_frame(&mut body, &fx.bytes(0, i));
                        }
                        gen_nanos.fetch_add(g.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        let t = Instant::now();
                        let r = c.request("POST", "/v1/blobs/batch", Some(BATCH_TYPE), &body, &[]);
                        let lat = t.elapsed().as_secs_f64();
                        r.and_then(|r| r.expect(200)).and_then(|r| {
                            let v = r.json()?;
                            let n = v["created"].as_u64().unwrap_or(0)
                                + v["existing"].as_u64().unwrap_or(0);
                            ensure!(n == end - start, "batch counted {n} of {}", end - start);
                            created
                                .fetch_add(v["created"].as_u64().unwrap_or(0), Ordering::Relaxed);
                            Ok(lat)
                        })
                    };
                    match outcome {
                        Ok(lat) => {
                            acked.fetch_add(end - start, Ordering::Relaxed);
                            latencies.lock().unwrap().push(lat);
                        }
                        Err(e) => failures
                            .lock()
                            .unwrap()
                            .push(format!("[{start},{end}): {e:#}")),
                    }
                    let done = acked.load(Ordering::Relaxed);
                    if done % (per * 16).max(10_000) < per {
                        println!(
                            "  acked {done}/{} after {:.1}s",
                            cfg.objects,
                            wall.elapsed().as_secs_f64()
                        );
                    }
                }
            });
        }
    });
    let ingest_secs = wall.elapsed().as_secs_f64();
    let acked = acked.load(Ordering::Relaxed);
    let failures = failures.lock().unwrap().clone();
    let mut lat = latencies.lock().unwrap().clone();
    lat.sort_by(f64::total_cmp);
    let achieved = acked as f64 / ingest_secs;
    let peak_rss = srv.peak_rss_kib();
    let ingest = json!({
        "mode": if cfg.batch == 0 { "single PUT".to_owned() } else { format!("blobs/batch x{}", cfg.batch) },
        "concurrency": cfg.concurrency,
        "attempted_objects": cfg.objects,
        "acknowledged_objects": acked,
        "created_objects": created.load(Ordering::Relaxed),
        "failed_requests": failures.len(),
        "failures_first": failures.iter().take(5).collect::<Vec<_>>(),
        "wall_seconds_monotonic": ingest_secs,
        "client_fixture_generation_seconds_summed_across_workers": gen_nanos.load(Ordering::Relaxed) as f64 / 1e9,
        "target_objects_per_second": cfg.target,
        "achieved_acknowledged_objects_per_second": achieved,
        "acknowledged_payload_bytes_per_second": if acked == cfg.objects { payload as f64 / ingest_secs } else { 0.0 },
        "request_latency_seconds": percentiles(&lat),
        "wire_request_body_bytes": if cfg.batch == 0 { payload } else { payload + cfg.objects * FRAME_HEADER as u64 },
        "server_peak_rss_kib": peak_rss,
    });
    println!(
        "ingest: {acked}/{} acked in {ingest_secs:.1}s = {achieved:.1}/s",
        cfg.objects
    );
    gates.add(
        "ingest.all_acknowledged",
        Gate::of(acked == cfg.objects && failures.is_empty()),
        true,
        format!(
            "{acked}/{} acknowledged, {} failed requests",
            cfg.objects,
            failures.len()
        ),
    );
    gates.add(
        "throughput.target",
        Gate::of(achieved >= cfg.target),
        false,
        format!(
            "achieved {achieved:.1}/s vs target {:.0}/s ({} x {} concurrency)",
            cfg.target,
            ingest["mode"].as_str().unwrap_or(""),
            cfg.concurrency
        ),
    );

    // ---- reads: stats, missing, fetch-batch (every object byte-exact), ranges
    let reads = Instant::now();
    let stats = admin
        .request("GET", "/v1/stats", None, &[], &[])?
        .expect(200)?
        .json()?;
    gates.add(
        "stats.totals",
        Gate::of(
            stats["blob_count"] == json!(cfg.objects) && stats["blob_bytes"] == json!(payload),
        ),
        true,
        format!(
            "blob_count={} blob_bytes={} expected {}/{}",
            stats["blob_count"], stats["blob_bytes"], cfg.objects, payload
        ),
    );
    let missing = count_missing(&mut admin, &ids)?;
    gates.add(
        "missing.none",
        Gate::of(missing == 0),
        true,
        format!("{missing} reported missing of {}", ids.len()),
    );
    let (exact, bytes_read, bad) = fetch_verify(addr, &fx, 0, cfg.objects, cfg.concurrency)?;
    gates.add(
        "fetch.byte_exact_all",
        Gate::of(exact == cfg.objects && bytes_read == payload && bad.is_empty()),
        true,
        format!(
            "{exact}/{} exact, {bytes_read} bytes, first problems {:?}",
            cfg.objects,
            bad.iter().take(3).collect::<Vec<_>>()
        ),
    );
    let range_ok = range_probe(&mut admin, &fx, cfg.objects)?;
    gates.add("get.range_head", Gate::of(range_ok.0), true, range_ok.1);
    let read_secs = reads.elapsed().as_secs_f64();

    // ---- layout and physical space accounting (live, before scrub/GC)
    let live = layout(&srv.data)?;
    let predicted = greedy_segments(lens.iter().map(|l| l + PACK_RECORD_OVERHEAD), SEGMENT_BYTES);
    let packs = live["pack_segments"].as_u64().unwrap_or(0) as u32;
    let pack_len = live["pack_bytes_logical"].as_u64().unwrap_or(0);
    let committed = committed_rows(&srv.data)?;
    gates.add(
        "packs.count_limit",
        Gate::of(packs >= 1 && packs <= cfg.max_packs),
        true,
        format!(
            "{packs} segments (limit {}, greedy prediction {predicted})",
            cfg.max_packs
        ),
    );
    gates.add(
        "packs.rotation_observed",
        Gate::of(packs == predicted && (predicted < 2 || committed.len() as u32 == packs)),
        true,
        format!("segments={packs} predicted={predicted} committed_rows={committed:?}"),
    );
    gates.add(
        "space.pack_bytes_exact",
        Gate::of(pack_len == record_bytes && committed.values().sum::<u64>() == record_bytes),
        true,
        format!("pack logical {pack_len} = records {record_bytes} (payload {payload} + {} x {PACK_RECORD_OVERHEAD})", cfg.objects),
    );
    let loose_micro = live["loose_blob_files"].as_u64().unwrap_or(u64::MAX);
    gates.add(
        "space.no_per_object_inodes",
        Gate::of(loose_micro == 0 && live["tmp_entries"] == json!(0)),
        true,
        format!(
            "loose blob files {loose_micro}, tmp entries {}, total data inodes {}",
            live["tmp_entries"], live["total_entries"]
        ),
    );

    // ---- live packed scrub (bounded slices over the control socket)
    let scrub = live_scrub(&srv)?;
    let scrub_objects = scrub["objects"].as_u64().unwrap_or(0);
    gates.add(
        "scrub.live_clean",
        Gate::of(
            scrub["state"] == "complete"
                && scrub["problems"] == json!(0)
                && scrub_objects >= cfg.objects,
        ),
        true,
        format!(
            "state={} objects={} bytes={} problems={} slices={}",
            scrub["state"], scrub_objects, scrub["bytes"], scrub["problems"], scrub["slices"]
        ),
    );

    // ---- GC plan report: unmarked objects are reported; sweep must refuse
    let gc = gc_report(addr, &mut admin, &ids, &lens, cfg.gc_unmarked)?;
    gates.add(
        "gc.inventory_counts_packed",
        Gate::of(
            gc["candidate_ids"] == json!(gc["expected_candidates"])
                && gc["candidate_bytes"] == json!(gc["expected_candidate_bytes"]),
        ),
        true,
        format!(
            "candidates {} / expected {}, bytes {} / {}",
            gc["candidate_ids"],
            gc["expected_candidates"],
            gc["candidate_bytes"],
            gc["expected_candidate_bytes"]
        ),
    );
    gates.add(
        "gc.sweep_refused_no_deletion",
        Gate::of(
            gc["sweep_status"] == json!(409)
                && gc["sweep_code"] == "sweep_disabled"
                && gc["candidates_still_readable"] == json!(true),
        ),
        true,
        format!(
            "sweep -> {} {}, unmarked still readable={}",
            gc["sweep_status"], gc["sweep_code"], gc["candidates_still_readable"]
        ),
    );
    let after_gc = layout_bytes(&srv.data)?;
    // Two different gates; never merged. GC-candidate compaction (dropping
    // live records a client no longer marks) needs sweep authority the
    // frozen v1 protocol withholds: it is unimplemented, not merely unmet.
    // The server's internal superseded-damage reclaim is implemented and is
    // qualified by the `reclaim` scenario; this fixture has no recorded
    // damage, so the internal policy must not have dropped a byte here.
    gates.add(
        "gc.compaction_reclaim",
        Gate::NotImplemented,
        false,
        format!("GC-candidate / live-record compaction: NOT_IMPLEMENTED (v1 sweep is 409 sweep_disabled; no protocol authority to drop unmarked live records). Candidates {} stayed readable; pack bytes before {pack_len} after {after_gc}. Internal superseded-damage reclaim is a separate, implemented policy: see the `reclaim` scenario", gc["candidate_ids"]),
    );
    gates.add(
        "internal_reclaim.idle_without_damage",
        Gate::of(after_gc == pack_len && pack_len == record_bytes),
        true,
        format!("no recorded damage, so internal reclaim must drop nothing: pack bytes before {pack_len} after {after_gc}, records {record_bytes}"),
    );

    // ---- clean stop, offline verify, restart and re-read
    srv.stop()?;
    let (ok, text) = srv.offline_verify()?;
    let expect = format!("verified blobs={} bytes={}", cfg.objects, payload);
    gates.add(
        "verify.offline_clean",
        Gate::of(ok && text.contains(&expect) && text.contains("problems=0")),
        true,
        text.trim().to_owned(),
    );
    let restart = Instant::now();
    let addr = srv.start()?;
    let restart_secs = restart.elapsed().as_secs_f64();
    let mut admin = http::Conn::new(addr, USER_TOKEN, TIMEOUT);
    let stats2 = admin
        .request("GET", "/v1/stats", None, &[], &[])?
        .expect(200)?
        .json()?;
    let (exact2, _, bad2) = fetch_verify(addr, &fx, 0, cfg.objects, cfg.concurrency)?;
    gates.add(
        "restart.all_readable",
        Gate::of(
            stats2["blob_count"] == json!(cfg.objects) && exact2 == cfg.objects && bad2.is_empty(),
        ),
        true,
        format!(
            "restart {restart_secs:.2}s, blob_count={}, {exact2} exact",
            stats2["blob_count"]
        ),
    );
    let layout2 = layout(&srv.data)?;
    srv.stop()?;
    let after_space = df(work);

    Ok(json!({
        "name": "scale",
        "fixture": {
            "objects": cfg.objects,
            "size_range": [cfg.sizes.0, cfg.sizes.1],
            "payload_bytes": payload,
            "pack_record_bytes": record_bytes,
            "unique_ids": unique.len(),
            "id_digest": hex::encode(blake3::hash(&ids.concat()).as_bytes()),
            "oracle_seconds": oracle_secs,
        },
        "ingest": ingest,
        "reads": {"seconds": read_secs, "stats": stats, "missing": missing, "fetched_exact": exact, "fetched_bytes": bytes_read},
        "layout_live": live,
        "layout_after_restart": layout2,
        "committed_rows": committed,
        "predicted_segments": predicted,
        "scrub": scrub,
        "gc": gc,
        "restart_seconds": restart_secs,
        "df_before": before_space,
        "df_after": after_space,
    }))
}

fn percentiles(sorted: &[f64]) -> Value {
    let at = |q: f64| {
        if sorted.is_empty() {
            Value::Null
        } else {
            json!(sorted[((sorted.len() - 1) as f64 * q).round() as usize])
        }
    };
    json!({"count": sorted.len(), "min": at(0.0), "p50": at(0.5), "p90": at(0.9), "p99": at(0.99), "max": at(1.0)})
}

fn count_missing(c: &mut http::Conn, ids: &[[u8; 32]]) -> Result<u64> {
    let mut missing = 0u64;
    for chunk in ids.chunks(MISSING_IDS) {
        let hexes: Vec<String> = chunk.iter().map(hex::encode).collect();
        let body = serde_json::to_vec(&json!({"ids": hexes}))?;
        let v = c
            .request(
                "POST",
                "/v1/blobs/missing",
                Some("application/json"),
                &body,
                &[],
            )?
            .expect(200)?
            .json()?;
        missing += v["missing"].as_array().context("missing array")?.len() as u64;
    }
    Ok(missing)
}

fn fetch_ids(c: &mut http::Conn, ids: &[[u8; 32]]) -> Result<Vec<Fetched>> {
    let mut out = Vec::new();
    let mut rest = ids;
    while !rest.is_empty() {
        let take = &rest[..rest.len().min(FETCH_IDS)];
        let hexes: Vec<String> = take.iter().map(hex::encode).collect();
        let body = serde_json::to_vec(&json!({"ids": hexes}))?;
        let r = c
            .request(
                "POST",
                "/v1/blobs/fetch-batch",
                Some("application/json"),
                &body,
                &[],
            )?
            .expect(200)?;
        let frames = parse_fetch(&r.body)?;
        ensure!(!frames.is_empty(), "fetch-batch returned no frames");
        ensure!(
            r.header("x-ssync-batch-returned") == Some(frames.len().to_string().as_str()),
            "returned header mismatch"
        );
        for (f, want) in frames.iter().zip(take) {
            ensure!(&f.1 == want, "fetch frame out of request order");
        }
        rest = &rest[frames.len()..];
        out.extend(frames);
    }
    Ok(out)
}

/// Fetch `[0, n)` of `stream` and compare every payload with the oracle.
fn fetch_verify(
    addr: std::net::SocketAddr,
    fx: &Fixture,
    stream: u32,
    n: u64,
    workers: u64,
) -> Result<(u64, u64, Vec<String>)> {
    let next = AtomicU64::new(0);
    let exact = AtomicU64::new(0);
    let bytes = AtomicU64::new(0);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                let mut c = http::Conn::new(addr, USER_TOKEN, TIMEOUT);
                loop {
                    let start = next.fetch_add(FETCH_IDS as u64, Ordering::Relaxed);
                    if start >= n {
                        return;
                    }
                    let end = (start + FETCH_IDS as u64).min(n);
                    let want: Vec<Vec<u8>> = (start..end).map(|i| fx.bytes(stream, i)).collect();
                    let ids: Vec<[u8; 32]> =
                        want.iter().map(|b| *blake3::hash(b).as_bytes()).collect();
                    match fetch_ids(&mut c, &ids) {
                        Ok(frames) => {
                            for (i, (f, w)) in frames.iter().zip(&want).enumerate() {
                                if f.0 == 0 && &f.2 == w {
                                    exact.fetch_add(1, Ordering::Relaxed);
                                    bytes.fetch_add(w.len() as u64, Ordering::Relaxed);
                                } else {
                                    bad.lock().unwrap().push(format!(
                                        "object {} status {}",
                                        start + i as u64,
                                        f.0
                                    ));
                                }
                            }
                        }
                        Err(e) => bad.lock().unwrap().push(format!("[{start},{end}): {e:#}")),
                    }
                }
            });
        }
    });
    Ok((
        exact.into_inner(),
        bytes.into_inner(),
        bad.into_inner().unwrap(),
    ))
}

fn range_probe(c: &mut http::Conn, fx: &Fixture, n: u64) -> Result<(bool, String)> {
    let mut checked = 0;
    for i in [0, n / 2, n - 1] {
        let b = fx.bytes(0, i);
        let id = hex::encode(blake3::hash(&b).as_bytes());
        let path = format!("/v1/blobs/{id}");
        let head = c.request("HEAD", &path, None, &[], &[])?;
        if head.status != 200 || head.header("content-length") != Some(b.len().to_string().as_str())
        {
            return Ok((
                false,
                format!(
                    "HEAD object {i}: {} {:?}",
                    head.status,
                    head.header("content-length")
                ),
            ));
        }
        let full = c.request("GET", &path, None, &[], &[])?;
        if full.status != 200 || full.body != b {
            return Ok((false, format!("GET object {i}: {}", full.status)));
        }
        let a = b.len() / 3;
        let z = (b.len() - 1).max(a);
        let part = c.request(
            "GET",
            &path,
            None,
            &[],
            &[("Range", &format!("bytes={a}-{z}"))],
        )?;
        if part.status != 206 || part.body != b[a..=z] {
            return Ok((false, format!("Range object {i}: {}", part.status)));
        }
        checked += 1;
    }
    Ok((
        true,
        format!("{checked} objects: HEAD length, full GET and single Range exact"),
    ))
}

fn live_scrub(srv: &Server) -> Result<Value> {
    let t = Instant::now();
    let started = srv.control("scrub start")?;
    let session = started["session"]
        .as_str()
        .context("scrub start refused")?
        .to_owned();
    let mut slices = 0u64;
    loop {
        let r = srv.control(&format!("scrub next {session}"))?;
        slices += 1;
        let state = r["scrub"].as_str().unwrap_or("refused").to_owned();
        if state != "pending" {
            let total = &r["total"];
            return Ok(json!({
                "state": state,
                "objects": total["objects"],
                "bytes": total["bytes"],
                "problems": total["problems"],
                "unstable": total["unstable"],
                "examined": total["examined"],
                "slices": slices,
                "seconds": t.elapsed().as_secs_f64(),
            }));
        }
        ensure!(slices < 10_000_000, "scrub did not finish");
    }
}

fn gc_report(
    addr: std::net::SocketAddr,
    user: &mut http::Conn,
    ids: &[[u8; 32]],
    lens: &[u64],
    unmarked: u64,
) -> Result<Value> {
    let mut gc = http::Conn::new(addr, GC_TOKEN, TIMEOUT);
    let vault = user.request(
        "PUT",
        "/v1/vault",
        Some("application/octet-stream"),
        b"q1-wrapped-header",
        &[("If-None-Match", "*")],
    )?;
    let etag = match vault.status {
        201 | 200 => vault
            .header("etag")
            .context("vault etag")?
            .trim_matches('"')
            .to_owned(),
        412 => {
            let g = user
                .request("GET", "/v1/vault", None, &[], &[])?
                .expect(200)?;
            g.header("etag")
                .context("vault etag")?
                .trim_matches('"')
                .to_owned()
        }
        s => bail!("vault create status {s}"),
    };
    let head = user
        .request("GET", "/v1/log/head", None, &[], &[])?
        .expect(200)?
        .json()?["seq"]
        .clone();
    let rid = hex::encode(&blake3::hash(b"q1 gc plan").as_bytes()[..16]);
    let plan = gc
        .request(
            "POST",
            "/v2/gc/plans",
            Some("application/json"),
            &serde_json::to_vec(&json!({"request_id": rid, "head": head, "vault_etag": etag, "coverage": "current-only"}))?,
            &[],
        )?
        .expect(201)?
        .json()?;
    let plan_id = plan["plan"].as_str().context("plan id")?.to_owned();
    let mut sorted: Vec<([u8; 32], u64)> = ids.iter().copied().zip(lens.iter().copied()).collect();
    sorted.sort_unstable();
    let unmarked = (unmarked as usize).min(sorted.len());
    let (left, marked) = sorted.split_at(unmarked);
    let mut digest = blake3::Hasher::new();
    let mut pages = 0u64;
    for (n, page) in marked.chunks(MARK_IDS).enumerate() {
        let bytes: Vec<u8> = page.iter().flat_map(|(id, _)| *id).collect();
        digest.update(&bytes);
        gc.request(
            "PUT",
            &format!("/v2/gc/plans/{plan_id}/marks/{n}"),
            Some("application/octet-stream"),
            &bytes,
            &[],
        )?
        .expect(201)?;
        pages += 1;
    }
    let seal_t = Instant::now();
    let seal = gc.request(
        "POST",
        &format!("/v2/gc/plans/{plan_id}/seal"),
        Some("application/json"),
        &serde_json::to_vec(&json!({"pages": pages, "ids": marked.len(), "digest": digest.finalize().to_hex().to_string()}))?,
        &[],
    )?;
    let seal_secs = seal_t.elapsed().as_secs_f64();
    let seal_status = seal.status;
    let seal_etag = seal.header("etag").map(str::to_owned);
    let sealed = seal.expect(200)?.json()?;
    let sweep = gc.request(
        "POST",
        &format!("/v2/gc/plans/{plan_id}/sweep"),
        Some("application/json"),
        &serde_json::to_vec(&json!({"manifest_digest": sealed["manifest_digest"], "request_id": hex::encode(&blake3::hash(b"q1 sweep").as_bytes()[..16])}))?,
        &[("If-Match", seal_etag.as_deref().unwrap_or("\"none\""))],
    )?;
    let sweep_code = sweep
        .json()
        .ok()
        .and_then(|v| v["error"]["code"].as_str().map(str::to_owned));
    let still: Vec<[u8; 32]> = left.iter().map(|(id, _)| *id).collect();
    let still_ok = if still.is_empty() {
        true
    } else {
        fetch_ids(user, &still)?.iter().all(|f| f.0 == 0)
    };
    Ok(json!({
        "plan": plan_id,
        "marked": marked.len(),
        "mark_pages": pages,
        "seal_status": seal_status,
        "seal_seconds": seal_secs,
        "candidate_ids": sealed["candidate_ids"],
        "candidate_bytes": sealed["candidate_bytes"],
        "sweepable": sealed["sweepable"],
        "reason": sealed["reason"],
        "expected_candidates": left.len(),
        "expected_candidate_bytes": left.iter().map(|(_, l)| l).sum::<u64>(),
        "sweep_status": sweep.status,
        "sweep_code": sweep_code,
        "candidates_still_readable": still_ok,
    }))
}

// ---------------------------------------------------------------- crash

struct CrashCfg {
    seed: u64,
    rounds: u32,
    batch: u64,
    concurrency: u64,
    sizes: (u32, u32),
    max_kill_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Acked,
    Unknown,
}

fn crash(bin: &Path, work: &Path, gates: &mut Gates, cfg: CrashCfg) -> Result<Value> {
    let fx = Fixture::new(cfg.seed, cfg.sizes.0..=cfg.sizes.1);
    let mut srv = Server::new(bin, work)?;
    let mut rng = blake3::Hasher::new_derive_key("ssync storage q1 kill schedule v1")
        .update(&cfg.seed.to_be_bytes())
        .finalize_xof();
    // Batches are (stream, count); stream = round * 1000 + worker sequence.
    let mut batches: BTreeMap<u32, (u64, Outcome)> = BTreeMap::new();
    let mut rounds = Vec::new();
    let mut lost_acked = 0u64;
    let mut wrong_bytes = 0u64;
    let mut retry_failures = 0u64;
    let mut restart_failures = 0u64;
    for round in 0..cfg.rounds {
        let addr = match srv.start() {
            Ok(a) => a,
            Err(e) => {
                restart_failures += 1;
                rounds.push(json!({"round": round, "restart_error": format!("{e:#}")}));
                break;
            }
        };
        // 1. Every previously acknowledged batch must be present and exact;
        //    every unknown batch may be partly present (exact) and must
        //    succeed on retry.
        let mut c = http::Conn::new(addr, USER_TOKEN, TIMEOUT);
        let mut present_unknown = 0u64;
        for (&stream, &(count, outcome)) in &batches {
            let want: Vec<Vec<u8>> = (0..count).map(|i| fx.bytes(stream, i)).collect();
            let ids: Vec<[u8; 32]> = want.iter().map(|b| *blake3::hash(b).as_bytes()).collect();
            let frames = fetch_ids(&mut c, &ids)?;
            for (f, w) in frames.iter().zip(&want) {
                match (f.0, outcome) {
                    (0, _) if &f.2 != w => wrong_bytes += 1,
                    (0, Outcome::Unknown) => present_unknown += 1,
                    (1, Outcome::Acked) => lost_acked += 1,
                    _ => {}
                }
            }
        }
        let unknown: Vec<u32> = batches
            .iter()
            .filter(|(_, (_, o))| *o == Outcome::Unknown)
            .map(|(s, _)| *s)
            .collect();
        for stream in &unknown {
            let count = batches[stream].0;
            let mut body = Vec::new();
            for i in 0..count {
                push_frame(&mut body, &fx.bytes(*stream, i));
            }
            let ok = c
                .request("POST", "/v1/blobs/batch", Some(BATCH_TYPE), &body, &[])
                .and_then(|r| r.expect(200))
                .and_then(|r| r.json())
                .is_ok_and(|v| {
                    v["created"].as_u64().unwrap_or(0) + v["existing"].as_u64().unwrap_or(0)
                        == count
                });
            if ok {
                batches.get_mut(stream).expect("batch").1 = Outcome::Acked;
            } else {
                retry_failures += 1;
            }
        }
        // 2. Concurrent load, then SIGKILL after a scheduled delay.
        let mut b = [0u8; 8];
        rng.fill(&mut b);
        let kill_ms = u64::from_be_bytes(b) % (cfg.max_kill_ms + 1);
        let stop = Arc::new(AtomicBool::new(false));
        let results = Arc::new(Mutex::new(Vec::<(u32, u64, Outcome)>::new()));
        let seq = Arc::new(AtomicU64::new(0));
        let t = Instant::now();
        std::thread::scope(|s| -> Result<()> {
            for _ in 0..cfg.concurrency {
                let (stop, results, seq, fx) =
                    (stop.clone(), results.clone(), seq.clone(), fx.clone());
                s.spawn(move || {
                    let mut c = http::Conn::new(addr, USER_TOKEN, Duration::from_secs(30));
                    while !stop.load(Ordering::Acquire) {
                        let n = seq.fetch_add(1, Ordering::Relaxed);
                        let stream = (round + 1) * 100_000 + n as u32;
                        let mut body = Vec::new();
                        for i in 0..cfg.batch {
                            push_frame(&mut body, &fx.bytes(stream, i));
                        }
                        let outcome = match c.request(
                            "POST",
                            "/v1/blobs/batch",
                            Some(BATCH_TYPE),
                            &body,
                            &[],
                        ) {
                            Ok(r) if r.status == 200 => Outcome::Acked,
                            _ => Outcome::Unknown,
                        };
                        results.lock().unwrap().push((stream, cfg.batch, outcome));
                        if outcome == Outcome::Unknown {
                            return;
                        }
                    }
                });
            }
            std::thread::sleep(Duration::from_millis(kill_ms));
            srv.kill()?;
            stop.store(true, Ordering::Release);
            Ok(())
        })?;
        let loaded = t.elapsed().as_secs_f64();
        let res = results.lock().unwrap().clone();
        let acked_now = res.iter().filter(|r| r.2 == Outcome::Acked).count();
        let unknown_now = res.len() - acked_now;
        for (stream, count, outcome) in res {
            batches.insert(stream, (count, outcome));
        }
        let packs =
            committed_and_lengths(&srv.data).unwrap_or_else(|e| json!({"error": format!("{e:#}")}));
        println!(
            "round {round}: kill at {kill_ms} ms; acked batches {acked_now}, unknown {unknown_now}; prior unknown present objects {present_unknown}"
        );
        rounds.push(json!({
            "round": round,
            "kill_after_ms": kill_ms,
            "load_seconds": loaded,
            "acked_batches": acked_now,
            "unknown_batches": unknown_now,
            "previous_unknown_retried": unknown.len(),
            "previous_unknown_objects_present_before_retry": present_unknown,
            "packs_after_kill": packs,
        }));
    }
    // Final recovery pass, then a clean stop and offline verify.
    let mut final_ok = false;
    let mut verify_text = String::new();
    let mut expected_objects = 0u64;
    let mut expected_payload = 0u64;
    let mut pack_exact = json!(null);
    if restart_failures == 0 {
        let addr = srv.start()?;
        let mut c = http::Conn::new(addr, USER_TOKEN, TIMEOUT);
        for (&stream, entry) in batches.iter_mut() {
            let want: Vec<Vec<u8>> = (0..entry.0).map(|i| fx.bytes(stream, i)).collect();
            let ids: Vec<[u8; 32]> = want.iter().map(|b| *blake3::hash(b).as_bytes()).collect();
            if entry.1 == Outcome::Unknown {
                let mut body = Vec::new();
                for w in &want {
                    push_frame(&mut body, w);
                }
                if c.request("POST", "/v1/blobs/batch", Some(BATCH_TYPE), &body, &[])
                    .and_then(|r| r.expect(200))
                    .is_ok()
                {
                    entry.1 = Outcome::Acked;
                } else {
                    retry_failures += 1;
                }
            }
            for (f, w) in fetch_ids(&mut c, &ids)?.iter().zip(&want) {
                match (f.0, entry.1) {
                    (0, _) if &f.2 != w => wrong_bytes += 1,
                    (1, Outcome::Acked) => lost_acked += 1,
                    _ => {}
                }
            }
            expected_objects += entry.0;
            expected_payload += want.iter().map(|w| w.len() as u64).sum::<u64>();
        }
        let record_bytes = expected_payload + expected_objects * PACK_RECORD_OVERHEAD;
        srv.stop()?;
        let (ok, text) = srv.offline_verify()?;
        verify_text = text.trim().to_owned();
        final_ok =
            ok && verify_text.contains(&format!(
                "verified blobs={expected_objects} bytes={expected_payload}"
            )) && verify_text.contains("problems=0");
        let lens = committed_and_lengths(&srv.data)?;
        let total: u64 = lens["segments"]
            .as_array()
            .map(|a| a.iter().filter_map(|s| s["file_bytes"].as_u64()).sum())
            .unwrap_or(0);
        pack_exact = json!({"pack_file_bytes": total, "expected_record_bytes": record_bytes, "detail": lens});
    }
    let kills = rounds
        .iter()
        .filter(|r| r.get("kill_after_ms").is_some())
        .count();
    gates.add(
        "crash.restarts",
        Gate::of(restart_failures == 0),
        true,
        format!("{kills} kills, {restart_failures} failed restarts"),
    );
    gates.add(
        "crash.acked_durable",
        Gate::of(lost_acked == 0),
        true,
        format!("{lost_acked} acknowledged objects absent after restart"),
    );
    gates.add(
        "crash.byte_exact",
        Gate::of(wrong_bytes == 0),
        true,
        format!("{wrong_bytes} objects with wrong bytes"),
    );
    gates.add(
        "crash.retry_reconciles",
        Gate::of(retry_failures == 0),
        true,
        format!("{retry_failures} failed retries of unacknowledged batches"),
    );
    gates.add(
        "crash.final_offline_verify",
        Gate::of(final_ok),
        true,
        verify_text.clone(),
    );
    gates.add(
        "crash.no_orphan_pack_bytes",
        Gate::of(pack_exact["pack_file_bytes"] == pack_exact["expected_record_bytes"]),
        true,
        format!(
            "pack file bytes {} vs unique records {}",
            pack_exact["pack_file_bytes"], pack_exact["expected_record_bytes"]
        ),
    );
    gates.add(
        "crash.power_loss",
        Gate::NotImplemented,
        false,
        "process SIGKILL only; page cache survives. No power-loss / flush-drop simulation was run",
    );
    Ok(json!({
        "name": "crash",
        "fixture": {"size_range": [cfg.sizes.0, cfg.sizes.1], "batch": cfg.batch, "concurrency": cfg.concurrency, "max_kill_ms": cfg.max_kill_ms},
        "rounds": rounds,
        "final": {"objects": expected_objects, "payload_bytes": expected_payload, "verify": verify_text, "packs": pack_exact},
    }))
}

// ---------------------------------------------------------------- filesystem evidence

fn layout(data: &Path) -> Result<Value> {
    let packs = data.join("packs");
    let mut segments = 0u64;
    let (mut logical, mut allocated) = (0u64, 0u64);
    let mut meta = BTreeMap::new();
    for e in std::fs::read_dir(&packs)? {
        let e = e?;
        let m = e.metadata()?;
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".pack") {
            segments += 1;
            logical += m.len();
            allocated += m.blocks() * 512;
        } else {
            meta.insert(
                name,
                json!({"bytes": m.len(), "allocated": m.blocks() * 512}),
            );
        }
    }
    let (mut loose_files, mut loose_bytes, mut total) = (0u64, 0u64, 0u64);
    walk(&data.join("blobs"), &mut |m| {
        if m.is_file() {
            loose_files += 1;
            loose_bytes += m.len();
        }
    })?;
    walk(data, &mut |_| total += 1)?;
    let tmp = std::fs::read_dir(data.join("tmp"))?.count();
    Ok(json!({
        "pack_segments": segments,
        "pack_bytes_logical": logical,
        "pack_bytes_allocated": allocated,
        "pack_metadata": meta,
        "loose_blob_files": loose_files,
        "loose_blob_bytes": loose_bytes,
        "tmp_entries": tmp,
        "total_entries": total,
    }))
}

fn layout_bytes(data: &Path) -> Result<u64> {
    Ok(layout(data)?["pack_bytes_logical"].as_u64().unwrap_or(0))
}

fn walk(dir: &Path, f: &mut dyn FnMut(&std::fs::Metadata)) -> Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let m = e.path().symlink_metadata()?;
        f(&m);
        if m.is_dir() {
            walk(&e.path(), f)?;
        }
    }
    Ok(())
}

fn committed_rows(data: &Path) -> Result<BTreeMap<u32, u64>> {
    let text = std::fs::read_to_string(data.join("packs/committed"))?;
    let mut rows = BTreeMap::new();
    for line in text.lines().skip(1) {
        if line.starts_with("checksum ") {
            break;
        }
        let (s, e) = line.split_once(' ').context("committed row")?;
        rows.insert(s.parse()?, e.parse()?);
    }
    Ok(rows)
}

fn committed_and_lengths(data: &Path) -> Result<Value> {
    let rows = committed_rows(data).ok();
    let mut segs = Vec::new();
    let mut names: Vec<_> = std::fs::read_dir(data.join("packs"))?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".pack"))
        .collect();
    names.sort();
    for n in names {
        let len = std::fs::metadata(data.join("packs").join(&n))?.len();
        segs.push(json!({"name": n, "file_bytes": len}));
    }
    Ok(json!({"committed": rows, "segments": segs}))
}

fn df(path: &Path) -> Value {
    let run = |args: &[&str]| {
        Command::new("df")
            .args(args)
            .arg(path)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_else(|e| format!("df failed: {e}"))
    };
    json!({"df_kib": run(&["-Pk"]), "df_inodes": run(&["-i"])})
}

fn sha256(path: &Path) -> Value {
    for (cmd, args) in [("sha256sum", vec![]), ("shasum", vec!["-a", "256"])] {
        if let Ok(o) = Command::new(cmd).args(&args).arg(path).output()
            && o.status.success()
        {
            return json!(
                String::from_utf8_lossy(&o.stdout)
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
            );
        }
    }
    Value::Null
}

fn environment(work: &Path) -> Value {
    let out = |c: &str, a: &[&str]| {
        Command::new(c)
            .args(a)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default()
    };
    let mount = if Path::new("/proc/mounts").exists() {
        // Longest mount-point prefix of the work directory.
        let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
        let w = work.to_string_lossy().into_owned();
        mounts
            .lines()
            .filter(|l| {
                let mp = l.split_whitespace().nth(1).unwrap_or("");
                w == mp || w.starts_with(&format!("{}/", mp.trim_end_matches('/')))
            })
            .max_by_key(|l| l.split_whitespace().nth(1).unwrap_or("").len())
            .unwrap_or("")
            .to_owned()
    } else {
        out("df", &[&work.to_string_lossy()])
    };
    json!({
        "uname": out("uname", &["-a"]),
        "cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
        "meminfo_total": std::fs::read_to_string("/proc/meminfo").ok().and_then(|m| m.lines().next().map(str::to_owned)),
        "work_dir": work,
        "work_mount": mount,
        "hostname": out("hostname", &[]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gates_exit_codes_separate_integrity_from_qualification() {
        let mut g = Gates::default();
        g.add("a", Gate::Pass, true, "");
        assert_eq!(g.exit(), 0);
        g.add("throughput", Gate::Fail, false, "");
        assert_eq!(g.exit(), 3);
        g.add("compaction", Gate::NotImplemented, false, "");
        assert_eq!(g.exit(), 3);
        g.add("durable", Gate::Fail, true, "");
        assert_eq!(g.exit(), 1);
    }

    #[test]
    fn percentiles_of_empty_and_sorted() {
        assert_eq!(percentiles(&[])["p50"], Value::Null);
        let v = percentiles(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        assert_eq!(v["p50"], json!(3.0));
        assert_eq!(v["max"], json!(5.0));
    }
}
