//! External driver linking the unmodified public `ssync_net` crate from 5d55f895.
//! Subcommands:
//!   tls-blocker <https-url> <token-file>
//!   h2c-concurrent <http-url> <token-file> <jobs> <blob-count> <batch-blobs>
//!   h2c-retry <http-url> <token-file> <mode: put-recover | get-recover | get-exhaust>
//!   h2c-pressure <http-url> <token-file> <jobs> <blobs-per-job>
use ssync_net::{BlobId, HttpRemote, PutOutcome, Remote, RemoteError, RetryRemote};
use std::{
    env, fs,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

fn read_token(path: &str) -> String {
    fs::read_to_string(path)
        .expect("read token file")
        .trim()
        .to_owned()
}

fn make_blob(seed: u64, size: usize) -> (BlobId, Vec<u8>) {
    let mut buf = vec![0u8; size];
    let mut x = seed ^ 0x9e37_79b9_7f4a_7c15;
    for chunk in buf.chunks_mut(8) {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let bytes = x.to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&bytes[..n]);
    }
    let id = *blake3::hash(&buf).as_bytes();
    (id, buf)
}

fn format_ops(stats: &ssync_net::ServerStats) -> String {
    match &stats.ops {
        Some(ops) => format!(
            "ops={{schema={}, active_uploads={}, upload_limit={:?}, rate_rejections_total={}, upload_rejections_total={}, disk_state={}}}",
            ops.schema,
            ops.active_uploads,
            ops.upload_limit,
            ops.rate_rejections_total,
            ops.upload_rejections_total,
            ops.disk_state
        ),
        None => "ops=None".to_owned(),
    }
}

fn cmd_tls_blocker(url: &str, token: &str) {
    let remote = HttpRemote::new(url, token).expect("HttpRemote::new");
    let start = Instant::now();
    let result = remote.health();
    let elapsed_ms = start.elapsed().as_millis();
    match result {
        Ok(h) => {
            eprintln!("UNEXPECTED_SUCCESS health={h:?} elapsed_ms={elapsed_ms}");
            std::process::exit(1);
        }
        Err(e) => {
            println!("tls_blocker_result=REJECTED elapsed_ms={elapsed_ms} error={e:?}");
        }
    }
}

fn cmd_h2c_concurrent(url: &str, token: &str, jobs: usize, blob_count: usize, batch_blobs: usize) {
    let remote = HttpRemote::new(url, token)
        .expect("HttpRemote::new")
        .with_h2c(true);
    let health = remote.health().expect("health");
    let stats0 = remote.stats().expect("stats0");
    assert_eq!(health.protocol_revision, Some(3));
    assert_eq!(stats0.protocol_revision, Some(3));
    assert!(health.has_capability("fetch_batch"));
    assert!(stats0.has_capability("blob_16m_framed"));

    if !stats0.vault_initialized {
        remote.create_vault(b"client-transport-qual-vault-v1").expect("create_vault");
    }

    // Build deterministic single-PUT corpus: sizes 4 KiB .. 256 KiB
    let mut single_blobs: Vec<(BlobId, Vec<u8>)> = Vec::with_capacity(blob_count);
    for i in 0..blob_count {
        let size = match i % 4 {
            0 => 4 * 1024,
            1 => 32 * 1024,
            2 => 128 * 1024,
            _ => 256 * 1024,
        };
        single_blobs.push(make_blob(1000 + i as u64, size));
    }
    let single_total_bytes: usize = single_blobs.iter().map(|(_, b)| b.len()).sum();

    // Build deterministic batch corpus: 2 KiB each
    let mut batch_items: Vec<(BlobId, Vec<u8>)> = Vec::with_capacity(batch_blobs);
    for i in 0..batch_blobs {
        batch_items.push(make_blob(100_000 + i as u64, 2048));
    }
    let batch_total_bytes: usize = batch_items.iter().map(|(_, b)| b.len()).sum();

    let retry = RetryRemote::new(remote.clone());
    let t0 = Instant::now();

    // Concurrent single PUTs
    let single_arc = Arc::new(single_blobs);
    let next_idx = Arc::new(AtomicUsize::new(0));
    let created = Arc::new(AtomicU64::new(0));
    let mut handles = Vec::new();
    for _ in 0..jobs {
        let r = retry.clone();
        let data = single_arc.clone();
        let idx = next_idx.clone();
        let c = created.clone();
        handles.push(thread::spawn(move || {
            loop {
                let i = idx.fetch_add(1, Ordering::Relaxed);
                if i >= data.len() {
                    break;
                }
                let (id, bytes) = &data[i];
                let out = r.put_blob(id, bytes).expect("put_blob");
                if out == PutOutcome::Created {
                    c.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let put_ms = t0.elapsed().as_millis();

    // Batch PUTs (chunks of 32)
    let t_bput = Instant::now();
    let mut batch_created = 0u64;
    for chunk in batch_items.chunks(32) {
        let refs: Vec<(BlobId, &[u8])> = chunk.iter().map(|(id, b)| (*id, b.as_slice())).collect();
        let res = retry.put_blobs_batch(&refs).expect("put_blobs_batch");
        batch_created += res.created as u64;
    }
    let bput_ms = t_bput.elapsed().as_millis();

    // Log append
    let rec_payload = format!("single={blob_count} batch={batch_blobs}").into_bytes();
    let rec_id = [0x42u8; 16];
    let head = retry.append_log(&rec_id, &rec_payload, Some(0)).expect("append_log");
    assert_eq!(head, 1);

    // Concurrent single GETs with byte-exact verification
    let t_get = Instant::now();
    let next_get = Arc::new(AtomicUsize::new(0));
    let verified_single = Arc::new(AtomicU64::new(0));
    let mut ghandles = Vec::new();
    for _ in 0..jobs {
        let r = retry.clone();
        let data = single_arc.clone();
        let idx = next_get.clone();
        let v = verified_single.clone();
        ghandles.push(thread::spawn(move || {
            loop {
                let i = idx.fetch_add(1, Ordering::Relaxed);
                if i >= data.len() {
                    break;
                }
                let (id, expected) = &data[i];
                let got = r.get_blob(id).expect("get_blob");
                assert_eq!(got.len(), expected.len(), "length mismatch on blob {i}");
                assert_eq!(got.as_slice(), expected.as_slice(), "byte mismatch on blob {i}");
                assert_eq!(blake3::hash(&got).as_bytes(), id, "blake3 mismatch on blob {i}");
                v.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    for h in ghandles {
        h.join().unwrap();
    }
    let get_ms = t_get.elapsed().as_millis();

    // Batch FETCH with byte-exact verification
    let t_bfetch = Instant::now();
    let mut verified_batch = 0u64;
    for chunk in batch_items.chunks(32) {
        let ids: Vec<BlobId> = chunk.iter().map(|(id, _)| *id).collect();
        let res = retry.fetch_blobs_batch(&ids).expect("fetch_blobs_batch");
        assert!(!res.truncated);
        assert_eq!(res.items.len(), chunk.len());
        for (item, (exp_id, exp_bytes)) in res.items.iter().zip(chunk.iter()) {
            assert_eq!(&item.id, exp_id);
            let got = item.bytes.as_deref().expect("missing batch item");
            assert_eq!(got, exp_bytes.as_slice());
            verified_batch += 1;
        }
    }
    let bfetch_ms = t_bfetch.elapsed().as_millis();

    // Log replay verification
    let page = retry.read_log(0, 10, 1024 * 1024).expect("read_log");
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].payload, rec_payload);

    let stats1 = retry.stats().expect("stats1");
    let total_ms = t0.elapsed().as_millis();
    println!(
        "h2c_concurrent_result=PASS jobs={} single_blobs={} single_created={} single_bytes={} batch_blobs={} batch_created={} batch_bytes={} verified_single={} verified_batch={} log_head={} put_ms={} bput_ms={} get_ms={} bfetch_ms={} total_ms={} server_blobs={} server_bytes={} {}",
        jobs,
        blob_count,
        created.load(Ordering::Relaxed),
        single_total_bytes,
        batch_blobs,
        batch_created,
        batch_total_bytes,
        verified_single.load(Ordering::Relaxed),
        verified_batch,
        stats1.log_head,
        put_ms,
        bput_ms,
        get_ms,
        bfetch_ms,
        total_ms,
        stats1.blob_count,
        stats1.blob_bytes,
        format_ops(&stats1)
    );
}

fn cmd_h2c_retry(url: &str, token: &str, mode: &str) {
    let remote = HttpRemote::new(url, token)
        .expect("HttpRemote::new")
        .with_h2c(true);
    // Default RetryRemote::new policy: retries=3, initial_delay=100ms, max_delay=1s
    let retry = RetryRemote::new(remote.clone());
    let (id, payload) = make_blob(7777, 16 * 1024);

    match mode {
        "put-recover" => {
            let t0 = Instant::now();
            let out = retry.put_blob(&id, &payload).expect("put_blob should recover after 2 resets");
            let elapsed_ms = t0.elapsed().as_millis();
            let got = retry.get_blob(&id).expect("get_blob verification");
            assert_eq!(got, payload);
            println!(
                "h2c_retry_mode=put-recover result=PASS outcome={out:?} elapsed_ms={elapsed_ms} bytes={} blake3={}",
                got.len(),
                hex::encode(id)
            );
        }
        "get-recover" => {
            // Ensure blob exists first via direct PUT (proxy reset prefix should target GET or blob)
            let out = retry.put_blob(&id, &payload).expect("seed put_blob");
            let t0 = Instant::now();
            let got = retry.get_blob(&id).expect("get_blob should recover after 2 resets");
            let elapsed_ms = t0.elapsed().as_millis();
            assert_eq!(got, payload);
            println!(
                "h2c_retry_mode=get-recover result=PASS seed_outcome={out:?} elapsed_ms={elapsed_ms} bytes={} blake3={}",
                got.len(),
                hex::encode(id)
            );
        }
        "get-exhaust" => {
            let t0 = Instant::now();
            let err = retry.get_blob(&id).expect_err("get_blob must fail after 4 resets (> retries=3)");
            let elapsed_ms = t0.elapsed().as_millis();
            let is_network = matches!(err, RemoteError::Network(_));
            assert!(is_network, "expected RemoteError::Network, got {err:?}");
            println!(
                "h2c_retry_mode=get-exhaust result=PASS elapsed_ms={elapsed_ms} error={err:?}"
            );
        }
        other => panic!("unknown retry mode: {other}"),
    }
}

fn cmd_h2c_pressure(url: &str, token: &str, jobs: usize, blobs_per_job: usize) {
    let remote = HttpRemote::new(url, token)
        .expect("HttpRemote::new")
        .with_h2c(true);
    let retry = RetryRemote::new(remote.clone());

    let ok_count = Arc::new(AtomicU64::new(0));
    let rate_limited_count = Arc::new(AtomicU64::new(0));
    let upload_busy_count = Arc::new(AtomicU64::new(0));
    let other_err_count = Arc::new(AtomicU64::new(0));
    let admission_observed = Arc::new(AtomicU64::new(0));
    let max_retry_after_ms = Arc::new(AtomicU64::new(0));

    let t0 = Instant::now();
    let mut handles = Vec::new();
    for w in 0..jobs {
        let r = retry.clone();
        let raw = remote.clone();
        let ok_c = ok_count.clone();
        let rl_c = rate_limited_count.clone();
        let ub_c = upload_busy_count.clone();
        let oe_c = other_err_count.clone();
        let adm_c = admission_observed.clone();
        let max_ra = max_retry_after_ms.clone();
        handles.push(thread::spawn(move || {
            for i in 0..blobs_per_job {
                let (id, payload) = make_blob(500_000 + (w * 1000 + i) as u64, 64 * 1024);
                match r.put_blob(&id, &payload) {
                    Ok(_) => {
                        ok_c.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(RemoteError::RateLimited { code, retry_after }) => {
                        if code == "upload_busy" {
                            ub_c.fetch_add(1, Ordering::Relaxed);
                        } else {
                            rl_c.fetch_add(1, Ordering::Relaxed);
                        }
                        if let Some(d) = retry_after {
                            let ms = d.as_millis() as u64;
                            max_ra.fetch_max(ms, Ordering::Relaxed);
                        }
                        if let Some(floor) = raw.upload_admission()
                            && !floor.remaining().is_zero()
                        {
                            adm_c.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(e) => {
                        eprintln!("unexpected pressure error: {e:?}");
                        oe_c.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let burst_ms = t0.elapsed().as_millis();

    let floor_rem = remote
        .upload_admission()
        .map(|f| f.remaining())
        .unwrap_or(Duration::ZERO);
    // Respect admission floor and verify post-pressure recovery succeeds with byte-exact roundtrip
    if !floor_rem.is_zero() {
        thread::sleep(floor_rem + Duration::from_millis(150));
    } else {
        thread::sleep(Duration::from_millis(1100));
    }
    let (rec_id, rec_payload) = make_blob(999_999, 16 * 1024);
    let rec_out = retry.put_blob(&rec_id, &rec_payload).expect("post-pressure put_blob");
    let rec_got = retry.get_blob(&rec_id).expect("post-pressure get_blob");
    assert_eq!(rec_got, rec_payload);

    let stats = retry.stats().expect("stats after pressure");
    println!(
        "h2c_pressure_result=PASS jobs={} attempted={} ok={} rate_limited={} upload_busy={} other_err={} admission_floor_nonzero_hits={} max_retry_after_ms={} floor_remaining_after_burst_ms={} burst_ms={} post_recovery={rec_out:?} {}",
        jobs,
        jobs * blobs_per_job,
        ok_count.load(Ordering::Relaxed),
        rate_limited_count.load(Ordering::Relaxed),
        upload_busy_count.load(Ordering::Relaxed),
        other_err_count.load(Ordering::Relaxed),
        admission_observed.load(Ordering::Relaxed),
        max_retry_after_ms.load(Ordering::Relaxed),
        floor_rem.as_millis(),
        burst_ms,
        format_ops(&stats)
    );
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: net_probe <subcommand> <url> <token-file> [args...]");
        std::process::exit(2);
    }
    let sub = args[1].as_str();
    let url = args[2].as_str();
    let token = read_token(&args[3]);
    match sub {
        "tls-blocker" => cmd_tls_blocker(url, &token),
        "h2c-concurrent" => {
            let jobs: usize = args[4].parse().unwrap();
            let blob_count: usize = args[5].parse().unwrap();
            let batch_blobs: usize = args[6].parse().unwrap();
            cmd_h2c_concurrent(url, &token, jobs, blob_count, batch_blobs);
        }
        "h2c-retry" => {
            cmd_h2c_retry(url, &token, &args[4]);
        }
        "h2c-pressure" => {
            let jobs: usize = args[4].parse().unwrap();
            let blobs_per_job: usize = args[5].parse().unwrap();
            cmd_h2c_pressure(url, &token, jobs, blobs_per_job);
        }
        other => {
            eprintln!("unknown subcommand: {other}");
            std::process::exit(2);
        }
    }
}
