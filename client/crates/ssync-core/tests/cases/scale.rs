use super::*;
use ssync_core::SortKey;
use std::time::Instant;

/// SSYNC_BENCH_CLI is a path list of release binaries to compare on identical data.
#[test]
#[ignore = "500,000-child real ssync path resolution and exhaustive listing"]
fn flat_folder_cli() {
    use std::process::{Command, Stdio};
    let bins =
        std::env::var_os("SSYNC_BENCH_CLI").expect("set SSYNC_BENCH_CLI to release binary path(s)");
    let (f, v) = Fixture::configured();
    for batch in 0..500 {
        f.append(
            (1..=1000)
                .map(|i| {
                    let n = batch * 1000 + i;
                    dir(n, 0, &format!("child-{n:06}"))
                })
                .collect(),
        );
    }
    v.sync_now().unwrap();
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 500_000);
    drop(v);
    for bin in std::env::split_paths(&bins) {
        for path in ["/child-500000", "/"] {
            let output = tempfile::tempfile().unwrap();
            Command::new("uptime").status().unwrap();
            let start = Instant::now();
            let status = Command::new(&bin)
                .arg("--state")
                .arg(f.tmp.path().join("data"))
                .args(["ls", path])
                .env("SSYNC_PASSWORD", "pass phrase")
                .stdout(Stdio::from(output.try_clone().unwrap()))
                .status()
                .unwrap();
            println!("{} ls {path}: {:?}", bin.display(), start.elapsed());
            Command::new("uptime").status().unwrap();
            assert!(status.success());
            assert_eq!(
                output.metadata().unwrap().len(),
                if path == "/" { 500_000 * 13 } else { 0 }
            );
        }
    }
}

#[test]
#[ignore = "release-mode 500,000-node end-to-end scale measurement"]
fn half_million() {
    assert!(
        !std::hint::black_box(cfg!(debug_assertions)),
        "run with cargo test --release"
    );
    let (f, v) = Fixture::configured();
    // Exactly 100 folders, 499,900 distinct, nonempty encrypted files. The first folder has
    // 5,000 direct children. Generate/upload real format blobs and seal batches of real ops.
    let mut ops = Vec::new();
    let mut n = 100u64;
    for folder in 1..=100 {
        ops.push(dir(folder, 0, &format!("อัลบั้ม {folder}")));
        let count = match folder {
            1 => 5000,
            2 => 4998,
            _ => 4999,
        };
        for i in 0..count {
            n += 1;
            let info = f.info(&n.to_be_bytes(), None);
            ops.push(file(
                n,
                folder,
                &format!("ภาพถ่าย {folder:03}-{i:04}.jpg"),
                info,
            ));
            if ops.len() >= 1000 {
                f.append(std::mem::take(&mut ops));
            }
        }
    }
    if !ops.is_empty() {
        f.append(ops);
    }
    assert_eq!(n, 500_000);
    // A sampler can attach to the test (not cargo) after fixture generation.
    println!("starting full_sync pid={}", std::process::id());
    assert!(
        std::process::Command::new("uptime")
            .status()
            .unwrap()
            .success()
    );
    let start = Instant::now();
    let result = v.sync_now().unwrap();
    let sync = start.elapsed();
    assert!(
        std::process::Command::new("uptime")
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(result.applied_records, result.head_seq);
    assert_eq!(result.rejected_records, 0);
    let session = v.export_session_key().unwrap();
    drop(v);
    // Cold means a new connection/statement/page cache. We don't evict kernel filesystem
    // caches (other workers share this machine). Timings exclude open/unlock and assertions.
    let v = f.open();
    v.unlock_with_session_key(session).unwrap();
    let list = || {
        v.list_children(text(1), SortKey::Name, false, 100, 1000)
            .unwrap()
    };
    assert!(
        std::process::Command::new("uptime")
            .status()
            .unwrap()
            .success()
    );
    let start = Instant::now();
    let one = list();
    let cold = start.elapsed();
    let start = Instant::now();
    let two = list();
    let warm = start.elapsed();
    assert_eq!(one.len(), 1000);
    assert_eq!(one, two);
    let start = Instant::now();
    let hits = v.search("ถ่าย 001-4999".into(), 0, 1000).unwrap();
    let search = start.elapsed();
    assert!(
        std::process::Command::new("uptime")
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "ภาพถ่าย 001-4999.jpg");
    assert_eq!(v.child_count(text(1)).unwrap(), 5000);
    let stats = v.folder_stats(ROOT_ID.into()).unwrap();
    assert_eq!(stats.file_count, 499900);
    assert_eq!(stats.dir_count, 100);
    // The first-page bulk search build must leave ordinary incremental
    // insert and rename indexing in place for every subsequent sync.
    let renamed = dir(1, 0, "renamed-album");
    f.append(vec![renamed, dir(n + 1, 0, "new-album")]);
    v.sync_now().unwrap();
    assert_eq!(
        v.search("renamed-album".into(), 0, 1).unwrap()[0].id,
        text(1)
    );
    assert_eq!(
        v.search("new-album".into(), 0, 1).unwrap()[0].id,
        text(n + 1)
    );
    println!(
        "full_sync={sync:?} cold_list_1000={cold:?} warm_list_1000={warm:?} search={search:?}"
    );
}
