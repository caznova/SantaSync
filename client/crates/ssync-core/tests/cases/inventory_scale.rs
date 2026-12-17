use super::*;
use std::{fs, process::Command, time::Instant};

fn timed<T>(label: &str, run: impl FnOnce() -> T) -> T {
    assert!(Command::new("uptime").status().unwrap().success());
    let start = Instant::now();
    let result = run();
    eprintln!("{label}: {:?}", start.elapsed());
    assert!(Command::new("uptime").status().unwrap().success());
    result
}

#[test]
#[ignore = "real 100,000 covered versions with one missing file, release mode"]
fn one_missing_of_a_hundred_thousand() {
    let (f, v) = Fixture::configured();
    let local = f.info(b"local", None);
    for batch in 0..100 {
        f.append(
            (1..=1000)
                .map(|i| {
                    let n = 1000 * batch + i;
                    file(
                        n,
                        0,
                        &format!("photo-{n}"),
                        if n == 100_000 {
                            f.info(b"missing", None)
                        } else {
                            local.clone()
                        },
                    )
                })
                .collect(),
        );
    }
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    v.read_file(text(1), 0, 5).unwrap();
    // Simulate the settled catalog after 99,999 whole reads, including their
    // actual physical shared ciphertext. No large synthetic network delay.
    f.db()
        .execute_batch(
            "INSERT OR IGNORE INTO verified SELECT src,op FROM nodes WHERE local_bytes=size",
        )
        .unwrap();
    assert_eq!(v.pin_download_step(0).unwrap().remaining_files, 1);
    let progress = timed("pin step, one missing of 100,000", || {
        v.pin_download_step(100).unwrap()
    });
    assert!(progress.done);
    assert_eq!(progress.downloaded_bytes, 48);
}

#[test]
#[ignore = "real 500,000-file cache on disk, release-mode inventory measurement"]
fn half_million_cached() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "bench".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let base = f.tmp.path().join("cache/blobs");
    for first in 0..256 {
        fs::create_dir(base.join(format!("{first:02x}"))).unwrap();
    }
    // Model finalized blobs left for reconciliation. Use distinct genuine ciphertexts,
    // real references, and real directory entries, not 500,000 copies of one id in SQL.
    let mut total = 0;
    for batch in 0..500 {
        let mut ops = Vec::with_capacity(1000);
        for i in 1..=1000 {
            let n: u64 = batch * 1000 + i;
            let info = f.info(&n.to_be_bytes(), None);
            let id = info.chunk_id(0).unwrap();
            let cipher = f.remote.get_blob(&id).unwrap();
            fs::write(f.blob_path(id), &cipher).unwrap();
            total += cipher.len() as u64;
            ops.push(file(n, 0, &format!("photo-{n:06}"), info));
        }
        f.append(ops);
    }
    let first = f.remote.read_log(0, 256, 32 << 20).unwrap();
    let bytes: usize = first.entries.iter().map(|e| e.payload.len()).sum();
    println!(
        "first page: {} frames, {bytes} payload bytes",
        first.entries.len()
    );
    drop(first);
    let events = gate.arm(&[ssync_net::CallKind::ReadLog]);
    let synced = std::thread::scope(|s| {
        let sync = s.spawn(|| v.sync_now().unwrap());
        let ready = events.recv().unwrap().1;
        timed(
            "first page response through next MemoryRemote reply",
            || {
                ready.send(()).unwrap();
                let observe = |search| {
                    let mut longest = std::time::Duration::ZERO;
                    loop {
                        let start = Instant::now();
                        let page = if search {
                            v.search("photo".into(), 0, 1).unwrap()
                        } else {
                            v.list_children(ROOT_ID.into(), ssync_core::SortKey::Name, false, 0, 1)
                                .unwrap()
                        };
                        longest = longest.max(start.elapsed());
                        if !page.is_empty() {
                            return longest;
                        }
                        std::thread::yield_now();
                    }
                };
                let search = s.spawn(move || observe(true));
                let browse = observe(false);
                let next = events.recv().unwrap().1;
                println!(
                    "longest first-page calls: list={browse:?}, search={:?}",
                    search.join().unwrap()
                );
                gate.disarm();
                next.send(()).unwrap();
            },
        );
        let result = sync.join().unwrap();
        let pid = std::process::id().to_string();
        assert!(
            Command::new("ps")
                .args(["-p", &pid, "-o", "rss="])
                .status()
                .unwrap()
                .success()
        );
        result
    });
    assert_eq!(synced.applied_records, 500);
    let first = timed("storage_stats including cold orphan adoption", || {
        v.storage_stats().unwrap()
    });
    assert_eq!(first.cache_bytes, total);
    v.set_pinned(text(1), true).unwrap();
    assert_eq!(v.read_file(text(1), 0, 8).unwrap(), 1u64.to_be_bytes());
    let p = timed(
        "pin_download_step: settled shards, one complete pin",
        || v.pin_download_step(1).unwrap(),
    );
    assert!(p.done);
    let stats = timed("storage_stats: settled shards", || {
        v.storage_stats().unwrap()
    });
    assert_eq!(stats.pinned_bytes + stats.cache_bytes, total);
    let freed = timed("evict_cache: settled shards, one eviction", || {
        v.evict_cache(1).unwrap()
    });
    assert_eq!(freed, 49);
    // A burst of downloads/evictions touches each shard. Change just the directory
    // stamps here so the three cold-enumeration measurements are comparable.
    let dirty = || {
        for first in 0..256 {
            fs::File::open(base.join(format!("{first:02x}")))
                .unwrap()
                .set_modified(std::time::SystemTime::now())
                .unwrap();
        }
    };
    dirty();
    assert!(
        timed("pin_download_step: 256 changed stamps", || v
            .pin_download_step(1)
            .unwrap())
        .done
    );
    dirty();
    assert_eq!(
        timed("storage_stats: 256 changed stamps", || v
            .storage_stats()
            .unwrap())
        .pinned_bytes,
        49
    );
    dirty();
    assert_eq!(
        timed("evict_cache: 256 changed stamps, one eviction", || v
            .evict_cache(1)
            .unwrap()),
        49
    );
}
