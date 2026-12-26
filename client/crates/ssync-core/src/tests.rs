use super::*;
use ssync_format::{LogRecord, Op, PutNode, random_id, seal_record};
use ssync_net::MemoryRemote;

#[cfg(unix)]
mod export_crash;
mod gc_legacy_recovery;
pub(crate) mod gc_scope_bind;
mod review17;
mod review23;

/// Ends the process at a named export failure point, with no destructors,
/// lock or requeue: the on-disk image of a kill at exactly that point.
pub(crate) fn export_cut(point: &str) {
    if std::env::var(export_crash::CUT).is_ok_and(|p| p == point) {
        std::process::exit(export_crash::EXIT);
    }
}
#[cfg(unix)]
pub(crate) mod session_bound;

#[test]
fn pin_observers_do_not_go_backwards_at_the_writer_cut() {
    use std::{sync::mpsc, thread};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (header, _, recovery) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote)).unwrap();
    v.configure("memory".into(), "token".into(), "d".into())
        .unwrap();
    v.unlock_with_recovery_key(recovery.to_text().to_string())
        .unwrap();
    let (commit, committed) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let mut cut = Some((commit, resume));
    v.unlocked()
        .unwrap()
        .db
        .wal_hook(Some(move |_: &mut rusqlite::hooks::Wal, _: i32| {
            if let Some((commit, resume)) = cut.take() {
                commit.send(()).unwrap();
                resume.recv().unwrap();
            }
            Ok(())
        }))
        .unwrap();
    thread::scope(|s| {
        let write = s.spawn(|| v.set_pinned(ROOT_ID.into(), true));
        committed.recv().unwrap();
        let listed = v.list_pins(0, 1);
        let counted = v.pin_count();
        release.send(()).unwrap();
        write.join().unwrap().unwrap();
        // Only one insertion, no removals. Once listed, it cannot be absent.
        let listed = listed.unwrap().len() as u64;
        let counted = counted.unwrap();
        assert!(
            listed <= counted,
            "list exposed {listed} before count returned {counted}"
        );
    });
}

#[test]
fn obsolete_pin_request_is_rejected_at_the_sql_commit() {
    use std::{sync::mpsc, thread};
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, _, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let mut request = v.unlocked().unwrap().request().unwrap();
    request.scope = RequestScope::PinWork(0);
    let (ready, committed) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    v.unlocked()
        .unwrap()
        .db
        .wal_hook(Some(move |_: &mut rusqlite::hooks::Wal, _: i32| {
            ready.send(()).unwrap();
            resume.recv().unwrap();
            Ok(())
        }))
        .unwrap();
    thread::scope(|s| {
        let write = s.spawn(|| v.set_pinned(ROOT_ID.into(), true));
        committed.recv().unwrap();
        let seen = v.pin_count().unwrap();
        let obsolete = matches!(v.resume(&request), Err(SsyncError::Cancelled));
        release.send(()).unwrap();
        write.join().unwrap().unwrap();
        assert_eq!(seen, 1);
        assert!(obsolete, "published pin without its revision");
    });
}

#[test]
#[ignore = "release measurement of one held query and 50 simultaneously live connections"]
fn review13_read_cost_at_half_million() {
    use std::{process::Command, sync::mpsc, thread};
    let rss = || {
        let out = Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .unwrap();
        String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse::<u64>()
            .unwrap()
    };
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (header, mk, rk) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote.clone())).unwrap();
    v.configure("memory".into(), "token".into(), "d".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    for batch in 0..4000 {
        let record = LogRecord {
            device_id: vec![1; 16],
            device_counter: batch + 1,
            ops: (1..=125)
                .map(|i| {
                    let n = batch * 125 + i;
                    Op::put(PutNode {
                        id: u128::from(n).to_be_bytes().to_vec(),
                        parent_id: vec![0; 16],
                        name: format!("photo-{n}"),
                        kind: 1,
                        ..Default::default()
                    })
                })
                .collect(),
            ..Default::default()
        };
        let rid = random_id().unwrap();
        remote
            .append_log(
                &rid,
                &seal_record(&mk.log_key(), header.vault_id(), &rid, &record).unwrap(),
                None,
            )
            .unwrap();
    }
    thread::scope(|s| {
        let (ready, held) = mpsc::channel();
        let (release, go) = mpsc::channel();
        let vref = &v;
        let one = s.spawn(move || {
            vref.query(|db, _| {
                let cursor =
                    || db.query_row("SELECT cursor FROM config", [], |r| r.get::<_, u64>(0));
                let old = cursor()?;
                ready.send(()).unwrap();
                go.recv().unwrap();
                Ok((old, cursor()?))
            })
        });
        held.recv().unwrap();
        let applied = v.sync_now();
        release.send(()).unwrap();
        assert_eq!(one.join().unwrap().unwrap(), (0, 0));
        assert_eq!(applied.unwrap().applied_records, 4000);
    });
    let path = tmp.path().join("store.db-wal");
    println!(
        "WAL after 500000 nodes with one internal query held across all 16 replies: {} bytes",
        path.metadata().unwrap().len()
    );
    let main = tmp.path().join("store.db");
    let before_close = main.metadata().unwrap().len();
    let key = v.export_session_key().unwrap();
    Command::new("uptime").status().unwrap();
    let start = std::time::Instant::now();
    v.lock().unwrap();
    println!(
        "lock after final reader released: {:?}, main {} -> {} bytes, remaining WAL {} bytes",
        start.elapsed(),
        before_close,
        main.metadata().unwrap().len(),
        path.metadata().map_or(0, |m| m.len())
    );
    Command::new("uptime").status().unwrap();
    v.unlock_with_session_key(key).unwrap();
    let setting = |db: &Connection| {
        db.query_row("SELECT (SELECT cache_size FROM pragma_cache_size),(SELECT CAST(page_size AS INTEGER) FROM pragma_page_size)",[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?)))
    };
    let g = v.unlocked().unwrap();
    println!(
        "writer/standby cache,page = {:?}/{:?}",
        setting(&g.db).unwrap(),
        setting(&g.standby.as_ref().unwrap().db).unwrap()
    );
    drop(g);
    let before = rss();
    thread::scope(|s| {
        let mut gates = Vec::new();
        for i in 1..=50 {
            let (ready, executing) = mpsc::channel();
            let (release, go) = mpsc::channel();
            gates.push(release);
            let vref = &v;
            s.spawn(move || {
                vref.query(|db, _| {
                    // Warm one reader at a time to avoid measuring a CPU scheduling storm.
                    let count = db.query_row(
                        "SELECT sum(length(folded)) FROM (SELECT folded FROM nodes LIMIT 65536)",
                        [],
                        |r| r.get::<_, u64>(0),
                    )?;
                    assert!(count > 0);
                    ready.send(setting(db)?).unwrap();
                    go.recv().unwrap();
                    Ok(())
                })
                .unwrap()
            });
            let limits = executing.recv().unwrap();
            if [1, 4, 50].contains(&i) {
                println!(
                    "{i} held reader(s), cache/page={limits:?}, RSS before={before} KiB, now={} KiB",
                    rss()
                );
            }
        }
        for gate in gates {
            gate.send(()).unwrap();
        }
    });
    v.lock().unwrap();
}

#[test]
fn sqlite_full_during_sync_reports_no_space_and_can_retry_the_entire_page() {
    let temp = tempfile::tempdir().unwrap();
    let remote = MemoryRemote::new();
    let (header, master, recovery) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let vault = Vault::open_with_remote(
        temp.path().join("data").to_str().unwrap().to_owned(),
        temp.path().join("cache").to_str().unwrap().to_owned(),
        Box::new(remote.clone()),
    )
    .unwrap();
    vault
        .configure("memory".into(), "test credential".into(), "dev".into())
        .unwrap();
    vault
        .unlock_with_recovery_key(recovery.to_text().to_string())
        .unwrap();
    let rid = random_id().unwrap();
    let record = LogRecord {
        device_id: random_id().unwrap().to_vec(),
        device_counter: 1,
        ops: (0..1000)
            .map(|i| {
                Op::put(PutNode {
                    id: random_id().unwrap().to_vec(),
                    parent_id: ssync_format::ROOT_ID.to_vec(),
                    kind: ssync_format::NodeKind::Dir as i32,
                    name: format!("folder {i}"),
                    ..Default::default()
                })
            })
            .collect(),
        ..Default::default()
    };
    remote
        .append_log(
            &rid,
            &seal_record(&master.log_key(), header.vault_id(), &rid, &record).unwrap(),
            None,
        )
        .unwrap();
    // max_page_count is connection-local. Exercise a real SQLite SQLITE_FULL, not an
    // injected error code or a write that fills the host's shared disk.
    {
        let g = vault.unlocked().unwrap();
        let pages: u32 =
            g.db.pragma_query_value(None, "page_count", |r| r.get(0))
                .unwrap();
        g.db.pragma_update(None, "max_page_count", pages).unwrap();
    }
    assert_eq!(vault.sync_now(), Err(SsyncError::NoSpace));
    assert_eq!(vault.child_count(ROOT_ID.into()).unwrap(), 0);
    vault
        .unlocked()
        .unwrap()
        .db
        .pragma_update(None, "max_page_count", 1_000_000)
        .unwrap();
    let result = vault.sync_now().unwrap();
    assert_eq!((result.applied_records, result.head_seq), (1, 1));
    assert_eq!(vault.child_count(ROOT_ID.into()).unwrap(), 1000);
}

#[cfg(unix)]
#[test]
fn final_owner_releases_directory_before_inherited_descriptor_closes() {
    let temp = tempfile::tempdir().unwrap();
    let owner = own(temp.path()).unwrap();
    let inherited = owner.0.try_clone().unwrap();
    assert!(own(temp.path()).is_err());
    drop(owner);
    let _next = own(temp.path()).unwrap();
    drop(inherited);
}

#[cfg(unix)]
#[test]
fn fork_exec_child_dropping_inherited_lease_does_not_unlock_parent() {
    use std::process::{Command, Stdio};
    const OWNER: &str = "SSYNC_TEST_LEASE_OWNER";
    if std::env::var_os(OWNER).is_some() {
        // stdin was dup'd from the live lock across exec. Drop the child's copy,
        // running the actual lease destructor on the shared open description.
        let file = File::from(rustix::io::dup(std::io::stdin()).unwrap());
        drop(DirectoryLock(
            file,
            std::env::var(OWNER).unwrap().parse().unwrap(),
        ));
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let lease = own(temp.path()).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::fork_exec_child_dropping_inherited_lease_does_not_unlock_parent",
            "--exact",
        ])
        .env(OWNER, std::process::id().to_string())
        .stdin(Stdio::from(lease.0.try_clone().unwrap()))
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        File::open(temp.path().join(".ssync-vault.lock"))
            .unwrap()
            .try_lock()
            .is_err(),
        "child released parent's lock"
    );
}

#[test]
fn deep_pin_page_seeks_by_rank_instead_of_visiting_skipped_rows() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, _, r) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote)).unwrap();
    v.configure("u".into(), "t".into(), "d".into()).unwrap();
    v.unlock_with_recovery_key(r.to_text().to_string()).unwrap();
    {
        let mut s = v.unlocked().unwrap();
        let tx = s.db.transaction().unwrap();
        for n in 1..=10_000u128 {
            let id = n.to_be_bytes();
            let name = format!("pin-{n:05}");
            tx.prepare_cached("INSERT INTO nodes(id,parent,name,display,folded,kind,mtime,seq,created,removed,visible,covered,size,mime,width,height,duration,taken) VALUES(?1,zeroblob(16),?2,?2,?2,1,0,1,1,0,1,1,0,'',0,0,0,0)").unwrap().execute(params![id,name]).unwrap();
            tx.prepare_cached("INSERT INTO pins(id,display) VALUES(?,?)")
                .unwrap()
                .execute(params![id, name])
                .unwrap();
        }
        tx.commit().unwrap();
    }
    v.sync_now().unwrap();
    let steps = Arc::new(AtomicUsize::new(0));
    let ctr = steps.clone();
    v.unlocked().unwrap().queries.instrument(|db| {
        db.progress_handler(
            64,
            Some(move || {
                ctr.fetch_add(64, Ordering::Relaxed);
                false
            }),
        )
        .unwrap()
    });
    let last = v.list_pins(9999, 1).unwrap();
    assert_eq!(last[0].node.name, "pin-10000");
    let steps = steps.load(Ordering::Relaxed);
    assert!(
        steps < 4_096,
        "deep pin page traversed the skipped entries: {steps} VM steps"
    );
}

static RESET_WALK: Mutex<Option<(PathBuf, Vault)>> = Mutex::new(None);
pub(super) fn reset_walk_started(path: &Path) {
    review17::reset_cut();
    if let Some((_, v)) = RESET_WALK.lock().unwrap().take_if(|(p, _)| p == path) {
        assert!(
            v.inner.try_lock().is_ok(),
            "reset holds session mutex during cache sweep"
        );
    }
}

#[test]
fn settled_pin_step_needs_no_change_watcher() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, _, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
    v.configure("u".into(), "t".into(), "d".into()).unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    assert!(v.pin_download_step(1).unwrap().done);
    assert!(
        !v.unlocked().unwrap().watching_pins,
        "set up pin change triggers with nothing left to fetch"
    );
}

#[test]
fn unchanged_restored_shard_is_not_reenumerated_on_every_stats_call() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, _, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let shard = tmp.path().join("blobs/ff");
    fs::create_dir(&shard).unwrap();
    for i in 0..100u32 {
        fs::write(shard.join(format!("ff{i:062x}")), [1]).unwrap();
    }
    // A backup restore can preserve a directory mtime from a clock that
    // was ahead. No one touches the shard once the first call starts.
    File::open(&shard)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(86400))
        .unwrap();
    assert_eq!(v.storage_stats().unwrap().cache_bytes, 100);
    let walked = v.unlocked().unwrap().inventory.1;
    assert_eq!(v.storage_stats().unwrap().cache_bytes, 100);
    assert_eq!(
        v.unlocked().unwrap().inventory.1,
        walked,
        "unchanged shard scanned twice"
    );
}

#[test]
fn external_purge_reconciliation_stops_between_missing_blobs() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, _, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let vault = Vault::open_with_remote(dir.clone(), dir, Box::new(remote)).unwrap();
    vault.configure("u".into(), "t".into(), "d".into()).unwrap();
    vault
        .unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let mut g = vault.unlocked().unwrap();
    fs::create_dir(tmp.path().join("blobs/ff")).unwrap();
    for i in 0..4 {
        let mut id = [255u8; 32];
        id[31] = i;
        g.db.execute(
            "INSERT INTO local(blob,bytes,thumb,used) VALUES(?,1,0,1)",
            [id],
        )
        .unwrap();
    }
    // Observe the first real DELETE (local is WITHOUT ROWID) in the last shard.
    g.db.execute_batch("CREATE TEMP TABLE removed(n); CREATE TEMP TRIGGER removed_blob AFTER DELETE ON local BEGIN INSERT INTO removed VALUES(1); END;").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let removed = Arc::new(AtomicUsize::new(0));
    let seen = removed.clone();
    let flag = stop.clone();
    g.db.update_hook(Some(move |_, _: &str, table: &str, _| {
        if table == "removed" {
            seen.fetch_add(1, Ordering::Relaxed);
            flag.store(true, Ordering::Release);
        }
    }))
    .unwrap();
    let result = g.disk.reconcile_local(&vault.blob_reads, &stop);
    assert_eq!(
        removed.load(Ordering::Relaxed),
        1,
        "kept deleting after cancellation"
    );
    assert_eq!(result, Err(SsyncError::Locked));
    assert_eq!(
        g.db.query_row("SELECT count(*) FROM local", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        4
    );
}

#[test]
fn reset_releases_session_before_walking_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let v = Vault::open(path.clone(), path).unwrap();
    *RESET_WALK.lock().unwrap() = Some((
        fs::canonicalize(tmp.path()).unwrap().join("blobs"),
        v.clone(),
    ));
    v.reset().unwrap();
}

#[test]
fn folder_stats_does_not_count_with_the_session_mutex_held() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, _, r) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote)).unwrap();
    v.configure("u".into(), "t".into(), "d".into()).unwrap();
    v.unlock_with_recovery_key(r.to_text().to_string()).unwrap();
    let held = Arc::new(AtomicBool::new(false));
    let observed = held.clone();
    let shell = Arc::downgrade(&v.inner);
    v.unlocked().unwrap().queries.instrument(|db| {
        db.progress_handler(
            1,
            Some(move || {
                if shell.upgrade().unwrap().try_lock().is_err() {
                    observed.store(true, Ordering::Relaxed);
                }
                false
            }),
        )
        .unwrap()
    });
    assert_eq!(v.folder_stats(ROOT_ID.into()).unwrap().file_count, 0);
    assert!(
        !held.load(Ordering::Relaxed),
        "folder_stats executed SQL with session mutex held"
    );
}

#[test]
fn local_whole_read_survives_sqlite_full_in_verification_bookkeeping() {
    use ssync_format::{self as fmt, FileKey, record::FileInfo};
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, mk, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote.clone())).unwrap();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let fk = FileKey::generate().unwrap();
    let blob = fmt::seal_chunk(&fk, 0, 2, 65536, b"ok").unwrap();
    let hash = fmt::blob_id(&blob);
    remote.put_blob(&hash, &blob).unwrap();
    let node = random_id().unwrap();
    let rid = random_id().unwrap();
    let record = LogRecord {
        device_id: rid.to_vec(),
        device_counter: 1,
        ops: vec![Op::put(PutNode {
            id: node.to_vec(),
            parent_id: fmt::ROOT_ID.to_vec(),
            name: "photo".into(),
            kind: 2,
            file: Some(FileInfo {
                format_version: 0,
                key_slots: Vec::new(),
                chunk_key_slots: Vec::new(),
                size: 2,
                chunk_size: 65536,
                content_hash: fmt::content_hash(b"ok").to_vec(),
                chunk_ids: hash.to_vec(),
                file_key: fk.as_bytes().to_vec(),
                thumb: None,
                media: None,
             chunk_lengths: Vec::new() }),
            ..Default::default()
        })],
        ..Default::default()
    };
    remote
        .append_log(
            &rid,
            &seal_record(&mk.log_key(), h.vault_id(), &rid, &record).unwrap(),
            None,
        )
        .unwrap();
    v.sync_now().unwrap();
    assert_eq!(v.read_file(hex::encode(node), 0, 1).unwrap(), b"o");
    v.set_space_reserve(u64::MAX).unwrap();
    {
        let g = v.unlocked().unwrap();
        let pages: u32 =
            g.db.pragma_query_value(None, "page_count", |r| r.get(0))
                .unwrap();
        g.db.pragma_update(None, "max_page_count", pages).unwrap();
        // Fill the last verified btree leaf with other source keys. This
        // exercises SQLite's real FULL error, never fills the host disk.
        let mut ins = g.db.prepare("INSERT INTO verified VALUES(0,?)").unwrap();
        let mut n = 0;
        loop {
            match ins.execute([n]) {
                Ok(_) => n += 1,
                Err(e) => {
                    assert_eq!(e.sqlite_error_code(), Some(rusqlite::ErrorCode::DiskFull));
                    break;
                }
            }
        }
    }
    let gets = remote.call_count(ssync_net::CallKind::GetBlob);
    let result = v.read_file(hex::encode(node), 0, 2);
    assert_eq!(remote.call_count(ssync_net::CallKind::GetBlob), gets);
    assert_eq!(
        result,
        Ok(b"ok".to_vec()),
        "the cached ciphertext and content hash verify without any allocation on disk"
    );
}

#[test]
fn short_term_search_does_not_hold_session_mutex_for_the_full_scan() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (header, _, recovery) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote)).unwrap();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(recovery.to_text().to_string())
        .unwrap();
    let held = Arc::new(AtomicUsize::new(0));
    {
        let mut g = v.unlocked().unwrap();
        let tx = g.db.transaction().unwrap();
        for n in 1..=2048u128 {
            tx.prepare_cached("INSERT INTO nodes(id,parent,name,display,folded,kind,mtime,seq,created,removed,visible,covered,size,mime,width,height,duration,taken) VALUES(?,zeroblob(16),'photo','photo','photo',1,0,1,1,0,1,0,0,'',0,0,0,0)").unwrap().execute([n.to_be_bytes()]).unwrap();
        }
        tx.commit().unwrap();
        let shell = Arc::downgrade(&v.inner);
        let held = held.clone();
        g.queries.instrument(|db| {
            db.progress_handler(
                128,
                Some(move || {
                    if shell.upgrade().unwrap().try_lock().is_err() {
                        held.fetch_add(128, Ordering::Relaxed);
                    }
                    false
                }),
            )
            .unwrap()
        });
    }
    assert!(v.search("z".into(), 0, 1).unwrap().is_empty());
    let steps = held.load(Ordering::Relaxed);
    assert!(
        steps < 1024,
        "{steps} scan VM steps with session mutex held"
    );
}

#[test]
fn saturated_scans_refuse_more_without_excluding_a_point_read() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, _, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    // Hold independent SQL leases; nesting doesn't depend on thread scheduling.
    fn hold(v: &Vault, n: usize) -> Result<()> {
        if n != 0 {
            return v.query(|_, _| hold(v, n - 1));
        }
        assert!(
            matches!(v.list_pins(0, 1), Err(SsyncError::Io(_))),
            "unbounded scan admission"
        );
        v.get_node(ROOT_ID.into())?;
        Ok(())
    }
    hold(&v, 50).unwrap();
    assert!(v.list_pins(0, 1).is_ok());
}

#[test]
fn held_query_is_one_snapshot_and_lock_interrupts_its_sql() {
    use std::{sync::mpsc, thread};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, _, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote)).unwrap();
    v.configure("test".into(), "token".into(), "d".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    thread::scope(|s| {
        let (ready, event) = mpsc::channel();
        let (go, held) = mpsc::channel();
        let vref = &v;
        let query=s.spawn(move ||vref.query(|db,_| {
            assert!(!index::explicit(db,&ssync_format::ROOT_ID)?);
            ready.send(()).unwrap();held.recv().unwrap();
            assert!(!index::explicit(db,&ssync_format::ROOT_ID)?);
            ready.send(()).unwrap();
            // Deliberately no natural end. Only SQLite cancellation ends this query.
            db.query_row("WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM n) SELECT count(*) FROM n",[],|r|r.get::<_,i64>(0))?; Ok(())
        }));
        event.recv().unwrap();
        v.set_pinned(ROOT_ID.into(), true).unwrap();
        assert_eq!(v.get_node(ROOT_ID.into()).unwrap().pin, PinState::Pinned);
        go.send(()).unwrap();
        event.recv().unwrap();
        v.lock().unwrap();
        assert_eq!(query.join().unwrap(), Err(SsyncError::Locked));
    });
}

thread_local! {
    static ON_RECOVERY_FAILURE: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    static JOIN_WRITER: std::cell::Cell<Option<std::sync::mpsc::Sender<bool>>> = const { std::cell::Cell::new(None) };
}
pub(super) fn recovery_failed() {
    if let Some(pause) = ON_RECOVERY_FAILURE.take() {
        pause();
    }
}

#[test]
fn session_unlock_consumes_input_under_the_session_mutex() {
    struct Input(Zeroizing<Vec<u8>>, Vault);
    impl AsRef<[u8]> for Input {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }
    impl Drop for Input {
        fn drop(&mut self) {
            assert!(
                self.1.inner.try_lock().is_err(),
                "key allocation survived session mutex release"
            );
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, mk, _) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_password("pw".into()).unwrap();
    v.lock().unwrap();
    for bytes in [mk.as_bytes().to_vec(), vec![1; 32], vec![0; 31]] {
        let _ = v.unlock_session_input(Input(Zeroizing::new(bytes), v.clone()));
    }
}

#[test]
fn failed_recovery_joins_the_writer_that_acquired_its_released_lane() {
    use std::{sync::mpsc, thread};
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, _, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    fs::write(tmp.path().join("blobs"), []).unwrap();
    let v = &v;
    thread::scope(|s| {
        let (failed, failure) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let unlock = s.spawn(move || {
            ON_RECOVERY_FAILURE.set(Some(Box::new(move || {
                failed.send(()).unwrap();
                paused.recv().unwrap();
            })));
            v.unlock_with_recovery_key(rk.to_text().to_string())
        });
        failure.recv().unwrap();
        let (active, started) = mpsc::channel();
        let (release, held) = mpsc::channel();
        let writer = s.spawn(move || {
            let req = v.unlocked()?.request()?;
            v.work(
                &req,
                |_| Ok(()),
                |_, (), stop| {
                    active.send(()).unwrap();
                    held.recv().unwrap();
                    assert!(
                        stop.load(std::sync::atomic::Ordering::Acquire),
                        "retired writer was not cancelled"
                    );
                    Ok(())
                },
                |_, ()| Ok(()),
            )
        });
        started.recv().unwrap();
        resume.send(()).unwrap();
        while v.state() == VaultState::Unlocked {
            thread::yield_now();
        }
        let (event, notice) = mpsc::channel();
        let locker = s.spawn(move || {
            JOIN_WRITER.set(Some(event.clone()));
            let result = v.lock();
            event.send(false).unwrap();
            result
        });
        let joined = notice.recv().unwrap();
        release.send(()).unwrap();
        assert!(
            joined,
            "lock acknowledged closure without joining the retired writer"
        );
        locker.join().unwrap().unwrap();
        assert!(matches!(unlock.join().unwrap(), Err(SsyncError::Io(_))));
        assert_eq!(writer.join().unwrap(), Err(SsyncError::Locked));
    });
}
pub(super) fn joining_writer() {
    // An applying-thread subscriber must not wait for itself. Turn the wait
    // into a deterministic failure rather than relying on a test timeout.
    if IN_LOCK_CALLBACK.get() {
        panic!("subscriber attempted to join its own writer");
    }
    if let Some(entered) = JOIN_WRITER.take() {
        entered.send(true).unwrap();
    }
}
thread_local! { static IN_LOCK_CALLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

#[test]
fn writer_unwind_does_not_poison_future_close_and_unlock() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, _, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let req = v.unlocked().unwrap().request().unwrap();
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _: Result<()> = v.work(
            &req,
            |_| Ok(()),
            |_, (), _| panic!("injected detached writer panic"),
            |_, ()| Ok(()),
        );
    }));
    assert!(unwound.is_err());
    let first = v.lock();
    let second = v.lock();
    let retry = v.unlock_with_recovery_key(rk.to_text().to_string());
    assert!(
        first.is_ok() && second.is_ok() && retry.is_ok(),
        "first={first:?}; second={second:?}; unlock={retry:?}"
    );
}

#[test]
fn synchronous_warning_subscriber_can_request_lock() {
    // Exercise the self-join guard explicitly, even when production warnings
    // no longer originate inside an active writer.
    with_warning_subscriber(
        |v| {
            IN_LOCK_CALLBACK.set(true);
            let result = v.lock();
            IN_LOCK_CALLBACK.set(false);
            assert!(matches!(result, Err(SsyncError::Io(_))));
        },
        |v| {
            let request = v.unlocked().unwrap().request().unwrap();
            v.work(
                &request,
                |_| Ok(()),
                |_, (), _| {
                    tracing::warn!("writer probe");
                    Ok(())
                },
                |_, ()| Ok(()),
            )
            .unwrap();
            v.lock().unwrap();
        },
    );
}

#[test]
fn synchronous_warning_subscriber_can_request_storage_stats() {
    with_warning_subscriber(
        |v| {
            // Fail at the deadlock edge, not after a scheduler-dependent timeout.
            assert!(
                v.lane.try_lock().is_ok(),
                "sync called subscriber with writer lane held"
            );
            assert!(v.storage_stats().unwrap().index_bytes > 0);
            v.lock().unwrap();
        },
        |v| assert_eq!(v.sync_now(), Err(SsyncError::Locked)),
    );
}

#[test]
fn locking_on_first_warning_suppresses_the_rest_of_the_page() {
    with_warning_subscriber(
        |v| {
            assert_eq!(
                v.state(),
                VaultState::Unlocked,
                "dispatched a retired warning"
            );
            v.lock().unwrap();
        },
        |v| {
            // A second warning in the same committed page, after the counter warning.
            let remote = v.unlocked().unwrap().endpoint().unwrap();
            remote
                .append_log(&random_id().unwrap(), b"bad frame", None)
                .unwrap();
            assert_eq!(v.sync_now(), Err(SsyncError::Locked));
        },
    );
}

fn with_warning_subscriber(on_warn: fn(&Vault), run: impl FnOnce(&Vault)) {
    use tracing::{Event, Metadata, Subscriber, span};
    struct OnWarn(Vault, fn(&Vault), Arc<std::sync::atomic::AtomicBool>);
    impl Subscriber for OnWarn {
        fn enabled(&self, meta: &Metadata<'_>) -> bool {
            *meta.level() == tracing::Level::WARN
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
        fn event(&self, _: &Event<'_>) {
            (self.1)(&self.0);
            self.2.store(true, std::sync::atomic::Ordering::Release);
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, mk, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote.clone())).unwrap();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    for _ in 0..2 {
        let rid = random_id().unwrap();
        let record = LogRecord {
            device_counter: 1,
            device_id: vec![1; 16],
            ..Default::default()
        };
        remote
            .append_log(
                &rid,
                &seal_record(&mk.log_key(), h.vault_id(), &rid, &record).unwrap(),
                None,
            )
            .unwrap();
    }
    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    tracing::subscriber::with_default(OnWarn(v.clone(), on_warn, called.clone()), || run(&v));
    assert!(called.load(std::sync::atomic::Ordering::Acquire));
}

static CREDIT_WRITE: Mutex<Option<(PathBuf, Vault)>> = Mutex::new(None);
pub(super) fn credit_write(path: &Path) {
    if let Some((_, v)) = CREDIT_WRITE.lock().unwrap().take_if(|(p, _)| p == path) {
        assert!(
            v.inner.try_lock().is_ok(),
            "bookkeeping SQL under the shell mutex"
        );
    }
}
static SOURCE_IO: Mutex<Option<(PathBuf, Vault)>> = Mutex::new(None);
pub(super) fn source_io(path: &Path) {
    if let Some((_, v)) = SOURCE_IO.lock().unwrap().take_if(|(p, _)| p == path) {
        assert!(
            v.inner.try_lock().is_ok(),
            "source decode under shell mutex"
        );
    }
}
static LOCAL_IO: Mutex<Option<(PathBuf, Vault)>> = Mutex::new(None);
thread_local! { static AT_LOCAL_READ: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) }; }
pub(super) fn local_io(path: &Path) {
    if let Some(f) = AT_LOCAL_READ.take() {
        f();
    }
    if let Some((_, v)) = LOCAL_IO.lock().unwrap().take_if(|(p, _)| p == path) {
        assert!(
            v.inner.try_lock().is_ok(),
            "cached file read holds the session mutex"
        );
    }
}

#[test]
fn evict_does_not_credit_an_object_held_by_a_live_local_read() {
    use ssync_format::{self as fmt, FileKey, record::FileInfo};
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (header, mk, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote.clone())).unwrap();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let fk = FileKey::generate().unwrap();
    let blob = fmt::seal_chunk(&fk, 0, 1, 65536, b"x").unwrap();
    let bid = fmt::blob_id(&blob);
    remote.put_blob(&bid, &blob).unwrap();
    let node = random_id().unwrap();
    let record = LogRecord {
        device_id: node.to_vec(),
        device_counter: 1,
        ops: vec![Op::put(PutNode {
            id: node.to_vec(),
            parent_id: fmt::ROOT_ID.to_vec(),
            name: "photo".into(),
            kind: 2,
            file: Some(FileInfo {
                format_version: 0,
                key_slots: Vec::new(),
                chunk_key_slots: Vec::new(),
                size: 1,
                chunk_size: 65536,
                file_key: fk.as_bytes().to_vec(),
                content_hash: fmt::content_hash(b"x").to_vec(),
                chunk_ids: bid.to_vec(),
                media: None,
                thumb: None,
             chunk_lengths: Vec::new() }),
            ..Default::default()
        })],
        ..Default::default()
    };
    let rid = random_id().unwrap();
    remote
        .append_log(
            &rid,
            &seal_record(&mk.log_key(), header.vault_id(), &rid, &record).unwrap(),
            None,
        )
        .unwrap();
    v.sync_now().unwrap();
    let r = v.open_file(hex::encode(node)).unwrap();
    assert_eq!(r.read(0, 1).unwrap(), b"x");
    let (done, result) = std::sync::mpsc::channel();
    let evictor = v.clone();
    // Drive eviction at the existing cache-hit hook, with the reader's file
    // open, but before it has read a single byte. No external descriptors.
    AT_LOCAL_READ.set(Some(Box::new(move || {
        done.send(evictor.evict_cache(1)).unwrap();
    })));
    assert_eq!(r.read(0, 1).unwrap(), b"x");
    assert_eq!(
        result.recv().unwrap(),
        Ok(0),
        "inode still served the local read after eviction returned"
    );
}

type StagedHook = Box<dyn FnOnce(&std::sync::atomic::AtomicBool) + Send>;
static PAGE_STAGED: Mutex<Option<(PathBuf, StagedHook)>> = Mutex::new(None);
pub(super) fn page_staged(path: &Path, stop: &std::sync::atomic::AtomicBool) {
    let hook = PAGE_STAGED.lock().unwrap().take_if(|(p, _)| p == path);
    if let Some((_, f)) = hook {
        f(stop);
    }
}

#[test]
fn browsing_and_local_reads_use_pre_page_snapshot_and_lock_aborts_writer() {
    use ssync_format::{FileKey, record::FileInfo};
    use std::{sync::mpsc, thread};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (header, mk, rk) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote.clone())).unwrap();
    v.configure("test".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let key = FileKey::generate().unwrap();
    let blob = ssync_format::seal_chunk(&key, 0, 1, 65536, b"x").unwrap();
    let hash = ssync_format::blob_id(&blob);
    remote.put_blob(&hash, &blob).unwrap();
    let id = random_id().unwrap();
    let text = hex::encode(id);
    let file = PutNode {
        id: id.to_vec(),
        parent_id: vec![0; 16],
        name: "snapshot".into(),
        kind: 2,
        file: Some(FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size: 1,
            chunk_size: 65536,
            chunk_ids: hash.to_vec(),
            content_hash: ssync_format::content_hash(b"x").to_vec(),
            file_key: key.as_bytes().to_vec(),
            media: None,
            thumb: None,
         chunk_lengths: Vec::new() }),
        ..Default::default()
    };
    let append = |seq, op| {
        let rid = random_id().unwrap();
        let rec = LogRecord {
            device_id: id.to_vec(),
            device_counter: seq,
            ops: vec![op],
            ..Default::default()
        };
        remote
            .append_log(
                &rid,
                &seal_record(&mk.log_key(), header.vault_id(), &rid, &rec).unwrap(),
                None,
            )
            .unwrap();
    };
    append(1, Op::put(file));
    v.sync_now().unwrap();
    let path = fs::canonicalize(tmp.path()).unwrap().join(STORE);
    *LOCAL_IO.lock().unwrap() = Some((path.clone(), v.clone()));
    let walks = v.unlocked().unwrap().inventory.1;
    v.read_file(text.clone(), 0, 1).unwrap();
    assert_eq!(v.storage_stats().unwrap().cache_bytes, 42);
    assert_eq!(
        v.unlocked().unwrap().inventory.1,
        walks,
        "catalogued publication caused a shard walk"
    );
    *CREDIT_WRITE.lock().unwrap() = Some((path.clone(), v.clone()));
    *SOURCE_IO.lock().unwrap() = Some((path.clone(), v.clone()));
    v.open_file(text.clone()).unwrap();
    assert!(SOURCE_IO.lock().unwrap().is_none());
    *LOCAL_IO.lock().unwrap() = Some((path.clone(), v.clone()));
    v.read_file(text.clone(), 0, 1).unwrap();
    assert!(LOCAL_IO.lock().unwrap().is_none());
    assert!(CREDIT_WRITE.lock().unwrap().is_none());
    // A deferred LRU write can fail after the page committed. Its counts must
    // not be cleared by an error return.
    // A record that changes nothing visible (FORMAT 5.1 refuses to seal base_seq 0): remove an absent node.
    append(2, Op::remove(random_id().unwrap(), 1));
    v.unlocked().unwrap().db.execute_batch("CREATE TEMP TRIGGER fail_touch BEFORE UPDATE OF used ON local BEGIN SELECT RAISE(ABORT,'touch failure'); END;").unwrap();
    thread::scope(|s| {
        let (ready, event) = mpsc::channel();
        let (done, release) = mpsc::channel::<()>();
        *PAGE_STAGED.lock().unwrap() = Some((
            path.clone(),
            Box::new(move |_| {
                ready.send(()).unwrap();
                let _ = release.recv();
            }),
        ));
        let task = s.spawn(|| v.sync_now());
        event.recv().unwrap();
        for _ in 0..32 {
            v.read_file(text.clone(), 0, 1).unwrap();
        }
        let credits = {
            let g = v.unlocked().unwrap();
            g.credits.pending_count() + g.uses.pending_count()
        };
        let mut retained = false;
        v.unlocked()
            .unwrap()
            .queries
            .instrument(|db| retained = !db.is_autocommit());
        drop(done);
        assert!(matches!(task.join().unwrap(), Err(SsyncError::Io(_))));
        assert!(
            retained,
            "repeated polls reacquired the WAL mark during one uncommitted page"
        );
        v.unlocked()
            .unwrap()
            .queries
            .instrument(|db| assert!(db.is_autocommit(), "old read mark reusable after commit"));
        assert_eq!(credits, 2, "repeated hits accumulated duplicate credits");
    });
    v.unlocked()
        .unwrap()
        .db
        .execute_batch("DROP TRIGGER fail_touch")
        .unwrap();
    assert_eq!(v.sync_now().unwrap().applied_records, 1);
    append(3, Op::remove(id, 1));
    let (ready, event) = mpsc::channel();
    let (cancelled, closing) = mpsc::channel();
    let (release, held) = mpsc::channel();
    *PAGE_STAGED.lock().unwrap() = Some((
        path,
        Box::new(move |stop| {
            ready.send(()).unwrap();
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                thread::yield_now();
            }
            cancelled.send(()).unwrap();
            held.recv().unwrap();
        }),
    ));
    thread::scope(|s| {
        let task = s.spawn(|| v.sync_now());
        event.recv().unwrap();
        assert_eq!(v.get_node(text.clone()).unwrap().name, "snapshot");
        assert_eq!(
            v.list_children(ROOT_ID.into(), SortKey::Name, false, 0, 1)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(v.search("snapshot".into(), 0, 1).unwrap().len(), 1);
        assert_eq!(v.read_file(text.clone(), 0, 1).unwrap(), b"x");
        let first = s.spawn(|| v.lock());
        closing.recv().unwrap();
        let (event, notice) = mpsc::channel();
        // Register only after the first locker entered the fence. The first
        // event from B must be joining the fence, not returning from lock().
        let vault = &v;
        let second = s.spawn(move || {
            JOIN_WRITER.set(Some(event.clone()));
            let result = vault.lock();
            event.send(false).unwrap();
            result
        });
        let joined = notice.recv().unwrap();
        release.send(()).unwrap();
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();
        assert!(
            joined,
            "second lock returned with the writer still inside the page"
        );
        assert_eq!(task.join().unwrap(), Err(SsyncError::Locked));
    });
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 1);
    assert!(v.sync_now().unwrap().changed);
}

pub(super) fn first_unlock_cut(step: &str) {
    if std::env::var("SSYNC_FIRST_UNLOCK_CUT").as_deref() == Ok(step) {
        std::process::exit(86); // no Rust/SQLite destructors
    }
}

#[test]
fn first_unlock_publication_boundaries() {
    use std::process::Command;
    if let Some(dir) = std::env::var_os("SSYNC_FIRST_UNLOCK_DIR") {
        let dir = PathBuf::from(dir);
        let remote = MemoryRemote::new();
        remote
            .create_vault(&fs::read(dir.with_extension("input")).unwrap())
            .unwrap();
        let v = Vault::open_with_remote(
            dir.display().to_string(),
            dir.display().to_string(),
            Box::new(remote),
        )
        .unwrap();
        v.configure("memory".into(), "credential".into(), "dev".into())
            .unwrap();
        v.unlock_with_password("test".into()).unwrap();
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (header, master, _) = VaultHeader::create("test").unwrap();
    for step in [
        "temp",
        "schema",
        "settings",
        "complete",
        "renamed",
        "published",
        "header-staged",
        "header-renamed",
        "finished",
    ] {
        let dir = tmp.path().join(step);
        fs::write(dir.with_extension("input"), header.to_json().unwrap()).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["tests::first_unlock_publication_boundaries", "--exact"])
            .env("SSYNC_FIRST_UNLOCK_DIR", &dir)
            .env("SSYNC_FIRST_UNLOCK_CUT", step)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(if step == "finished" { 0 } else { 86 }));
        let configured = matches!(step, "header-renamed" | "finished");
        let published = configured || matches!(step, "renamed" | "published" | "header-staged");
        assert_eq!(dir.join(STORE).exists(), published);
        assert_eq!(dir.join(HEADER).exists(), configured);
        if published {
            let db = open_store_read_only(&dir, &master.local_key()).unwrap();
            assert_eq!(
                db.query_row("SELECT device FROM config", [], |r| r.get::<_, String>(0))
                    .unwrap(),
                "dev"
            );
        }
        let v = Vault::open_with_remote(
            dir.display().to_string(),
            dir.display().to_string(),
            Box::new(MemoryRemote::new()),
        )
        .unwrap();
        assert!(
            fs::read_dir(&dir).unwrap().all(|e| {
                let name = e.unwrap().file_name();
                let name = name.to_string_lossy();
                !name.starts_with(".ssync-") || name == ".ssync-vault.lock"
            }),
            "abandoned write after {step}"
        );
        if configured {
            v.unlock_with_password("test".into()).unwrap();
        } else {
            assert_eq!(v.state(), VaultState::NotConfigured);
            assert_eq!(
                v.unlock_with_password("test".into()),
                Err(SsyncError::NotConfigured)
            );
            assert_eq!(dir.join(STORE).exists(), published);
        }
    }
}

#[test]
fn lock_at_deferred_checkpoint_admission_does_not_backfill_the_store() {
    lock_at_checkpoint(false);
}

#[test]
fn interrupt_between_final_check_and_checkpoint_step_is_not_lost() {
    lock_at_checkpoint(true);
}

type CheckpointCut = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
thread_local! { static CHECKPOINT_STEP: std::cell::Cell<Option<CheckpointCut>> = const { std::cell::Cell::new(None) }; }
pub(super) fn checkpoint_step() {
    if let Some((ready, go)) = CHECKPOINT_STEP.take() {
        ready.send(()).unwrap();
        go.recv().unwrap();
    }
}
fn lock_at_checkpoint(at_step: bool) {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::{sync::mpsc, thread};
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, _, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let (admitted, event) = mpsc::channel();
    let (release, go) = mpsc::channel();
    let mut cut = Some((admitted, go));
    {
        let mut g = v.unlocked().unwrap();
        g.db.execute_batch("BEGIN; CREATE TABLE backlog(data); INSERT INTO backlog VALUES(zeroblob(20971520)); COMMIT").unwrap();
        let mut gate = if at_step { None } else { cut.take() };
        g.db.authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Pragma {
                    pragma_name: "busy_timeout",
                    pragma_value: None
                }
            ) && let Some((ready, go)) = gate.take()
            {
                ready.send(()).unwrap();
                go.recv().unwrap();
            }
            Authorization::Allow
        }))
        .unwrap();
    }
    let size = || tmp.path().join(STORE).metadata().unwrap().len();
    let before = size();
    thread::scope(|s| {
        let vault = &v;
        let job = s.spawn(move || {
            CHECKPOINT_STEP.set(cut);
            vault.storage_stats()
        });
        event.recv().unwrap();
        let (join, joining) = mpsc::channel();
        let vault = &v;
        let close = s.spawn(move || {
            JOIN_WRITER.set(Some(join));
            vault.lock()
        });
        joining.recv().unwrap(); // cancel() has already interrupted the connection
        release.send(()).unwrap();
        close.join().unwrap().unwrap();
        assert!(matches!(job.join().unwrap(), Err(SsyncError::Locked)));
    });
    assert_eq!(
        size(),
        before,
        "writer backfilled the WAL while lock was joining it"
    );
}

#[test]
fn short_foreground_commit_does_not_checkpoint_after_reader_release() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (h, mk, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let ro = open_store_read_only(tmp.path(), &mk.local_key()).unwrap();
    ro.execute_batch("BEGIN; SELECT cursor FROM config")
        .unwrap();
    let g = v.unlocked().unwrap();
    g.db.execute_batch(
        "BEGIN; CREATE TABLE backlog(data); INSERT INTO backlog VALUES(zeroblob(20971520)); COMMIT",
    )
    .unwrap();
    drop(ro);
    let before = g.index_path.metadata().unwrap().len();
    g.db.execute("UPDATE config SET changed=1", []).unwrap();
    assert_eq!(
        g.index_path.metadata().unwrap().len(),
        before,
        "checkpoint inside foreground commit"
    );
}

#[test]
fn lock_leaves_committed_wal_for_normal_and_post_kill_reopen() {
    use std::{
        io::{BufRead, BufReader, Write},
        process::{Command, Stdio},
    };
    const CHILD: &str = "SSYNC_TEST_FAST_LOCK_DIR";
    if let Ok(dir) = std::env::var(CHILD) {
        let v = Vault::open_with_remote(dir.clone(), dir, Box::new(MemoryRemote::new())).unwrap();
        v.unlock_with_password("test".into()).unwrap();
        v.set_pinned(ROOT_ID.into(), false).unwrap();
        v.lock().unwrap();
        println!("FAST_LOCK_RETURNED");
        std::io::stdout().flush().unwrap();
        loop {
            std::thread::park();
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (header, _, _) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let open =
        || Vault::open_with_remote(dir.clone(), dir.clone(), Box::new(remote.clone())).unwrap();
    let v = open();
    v.configure("test".into(), "token".into(), "device".into())
        .unwrap();
    v.unlock_with_password("test".into()).unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let main = tmp.path().join(STORE);
    let wal = side_path(&main, "-wal");
    let before = fs::read(&main).unwrap();
    let bytes = wal.metadata().unwrap().len();
    assert!(bytes > 0);
    v.lock().unwrap();
    assert_eq!(
        wal.metadata().map_or(0, |m| m.len()),
        bytes,
        "lock checkpointed WAL"
    );
    assert!(
        fs::read(main).unwrap() == before,
        "lock wrote main database"
    );
    v.unlock_with_password("test".into()).unwrap();
    assert_eq!(v.pin_count().unwrap(), 1);
    drop(v);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::lock_leaves_committed_wal_for_normal_and_post_kill_reopen",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, dir.as_str())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let locked = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .any(|s| s.unwrap().contains("FAST_LOCK_RETURNED"));
    if locked {
        child.kill().unwrap();
    }
    child.wait().unwrap();
    assert!(locked);
    let v = open();
    v.unlock_with_password("test".into()).unwrap();
    assert_eq!(v.pin_count().unwrap(), 0);
}

const BLOB_CUT: &str = "SSYNC_TEST_BLOB_INSTALL_CUT";
pub(super) fn before_blob_install() {
    if std::env::var_os("SSYNC_TEST_BLOB_STAGE_BARRIER").is_some() {
        use std::io::Write;
        println!("BLOB_STAGED");
        std::io::stdout().flush().unwrap();
        loop {
            std::thread::park();
        }
    }
}
pub(super) fn after_blob_install() {
    if std::env::var_os(BLOB_CUT).is_some() {
        std::process::exit(87);
    }
}
#[test]
fn abrupt_exit_after_blob_install_before_accounting() {
    use ssync_format::{self as fmt, record::FileInfo};
    let node_id = [1; 16];
    if let Some(dir) = std::env::var_os(BLOB_CUT) {
        let dir = PathBuf::from(dir).display().to_string();
        let remote = MemoryRemote::new();
        let (h, key, _) = VaultHeader::create("test").unwrap();
        remote.create_vault(&h.to_json().unwrap()).unwrap();
        let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote.clone())).unwrap();
        v.configure("memory".into(), "credential".into(), "dev".into())
            .unwrap();
        v.unlock_with_password("test".into()).unwrap();
        let fk = fmt::FileKey::generate().unwrap();
        let cs = fmt::blob::MIN_CHUNK_SIZE;
        let bytes = fmt::seal_chunk(&fk, 0, 1, cs, b"x").unwrap();
        let hash = fmt::blob_id(&bytes);
        remote.put_blob(&hash, &bytes).unwrap();
        let rid = fmt::random_id().unwrap();
        let op = Op::put(PutNode {
            id: node_id.to_vec(),
            parent_id: fmt::ROOT_ID.to_vec(),
            name: "x".into(),
            kind: fmt::NodeKind::File as i32,
            file: Some(FileInfo {
                format_version: 0,
                key_slots: Vec::new(),
                chunk_key_slots: Vec::new(),
                size: 1,
                content_hash: fmt::content_hash(b"x").to_vec(),
                file_key: fk.as_bytes().to_vec(),
                chunk_size: cs,
                chunk_ids: hash.to_vec(),
                thumb: None,
                media: None,
             chunk_lengths: Vec::new() }),
            ..Default::default()
        });
        let record = LogRecord {
            device_id: rid.to_vec(),
            device_counter: 1,
            ops: vec![op],
            ..Default::default()
        };
        remote
            .append_log(
                &rid,
                &seal_record(&key.log_key(), h.vault_id(), &rid, &record).unwrap(),
                None,
            )
            .unwrap();
        v.sync_now().unwrap();
        v.read_file(hex::encode(node_id), 0, 1).unwrap();
        panic!("cut was not reached");
    }
    let tmp = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::abrupt_exit_after_blob_install_before_accounting",
            "--exact",
        ])
        .env(BLOB_CUT, tmp.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(87));
    let h = VaultHeader::from_json(&fs::read(tmp.path().join(HEADER)).unwrap()).unwrap();
    let mk = h.open_with_password("test").unwrap();
    let db = open_store_read_only(tmp.path(), &mk.local_key()).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM local", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    drop(db);
    let dir = tmp.path().display().to_string();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(MemoryRemote::new())).unwrap();
    v.unlock_with_session_key(mk.as_bytes().to_vec()).unwrap();
    assert_eq!(v.storage_stats().unwrap().cache_bytes, 42);
    assert_eq!(v.folder_stats(ROOT_ID.into()).unwrap().local_bytes, 1);
    assert_eq!(v.read_file(hex::encode(node_id), 0, 1).unwrap(), b"x");
    assert_eq!(v.clear_cache().unwrap(), 42);
}

#[test]
fn killed_private_blob_write_is_cleaned_on_open_before_unlock() {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
    };
    let tmp = tempfile::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::abrupt_exit_after_blob_install_before_accounting",
            "--exact",
            "--nocapture",
        ])
        .env(BLOB_CUT, tmp.path())
        .env("SSYNC_TEST_BLOB_STAGE_BARRIER", "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(
        BufReader::new(child.stdout.take().unwrap())
            .lines()
            .any(|s| s.unwrap().contains("BLOB_STAGED"))
    );
    child.kill().unwrap();
    child.wait().unwrap();
    let parts = || {
        fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| {
                let p = e.unwrap().path();
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".ssync-part-")
                    .then_some(p)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(parts().len(), 1);
    let dir = tmp.path().display().to_string();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(MemoryRemote::new())).unwrap();
    assert_eq!(v.state(), VaultState::Locked);
    assert!(parts().is_empty());
    v.unlock_with_password("test".into()).unwrap();
    assert_eq!(v.storage_stats().unwrap().cache_bytes, 0);
}

const CRASH_DIR: &str = "SSYNC_TEST_CRASH_HEADER_DIR";

pub(super) fn before_header_rename(data: &Path) {
    if std::env::var_os(CRASH_DIR).as_deref() == Some(data.as_os_str()) {
        use std::io::Write;
        println!("HEADER_STAGED");
        std::io::stdout().flush().unwrap();
        loop {
            std::thread::park();
        }
    }
}

#[test]
fn kill_between_header_fsync_and_rename() {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
    };
    if let Some(dir) = std::env::var_os(CRASH_DIR) {
        let dir = PathBuf::from(dir);
        let remote = MemoryRemote::new();
        remote
            .create_vault(&fs::read(dir.with_extension("replacement")).unwrap())
            .unwrap();
        let v = Vault::open_with_remote(
            dir.display().to_string(),
            dir.display().to_string(),
            Box::new(remote),
        )
        .unwrap();
        v.unlock_with_password("original".into()).unwrap();
        v.sync_now().unwrap();
        panic!("rename barrier was not reached");
    }
    let tmp = tempfile::tempdir().unwrap();
    let (h, _, rk) = VaultHeader::create("original").unwrap();
    let original = h.to_json().unwrap();
    let replacement = h
        .reset_password(&rk, "replacement")
        .unwrap()
        .to_json()
        .unwrap();
    let path = fs::canonicalize(tmp.path()).unwrap().join("vault");
    fs::write(path.with_extension("replacement"), &replacement).unwrap();
    let remote = MemoryRemote::new();
    remote.create_vault(&original).unwrap();
    let open = || {
        Vault::open_with_remote(
            path.display().to_string(),
            path.display().to_string(),
            Box::new(remote.clone()),
        )
        .unwrap()
    };
    let v = open();
    v.configure("memory".into(), "token".into(), "test".into())
        .unwrap();
    v.unlock_with_password("original".into()).unwrap();
    drop(v);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::kill_between_header_fsync_and_rename",
            "--exact",
            "--nocapture",
        ])
        .env(CRASH_DIR, &path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(
        BufReader::new(child.stdout.take().unwrap())
            .lines()
            .any(|s| s.unwrap().contains("HEADER_STAGED"))
    );
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(fs::read(path.join("header")).unwrap(), original);
    let stages = || {
        fs::read_dir(&path)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".ssync-header-")
            })
            .count()
    };
    assert_eq!(stages(), 1);
    let v = open();
    assert_eq!(stages(), 0);
    v.unlock_with_password("original".into()).unwrap();
    remote
        .replace_vault(&replacement, &remote.get_vault().unwrap().unwrap().etag)
        .unwrap();
    v.sync_now().unwrap();
    v.lock().unwrap();
    assert_eq!(fs::read(path.join("header")).unwrap(), replacement);
    v.unlock_with_password("replacement".into()).unwrap();
}

/// Fail the next first unlock of this (canonical) data directory just before the header write.
pub(crate) static FAIL_BEFORE_HEADER: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The window between creating store.db and writing header (CLIENT_API.md section 4): the
/// vault stays not configured, nothing is half-trusted, and the next configure starts over.
#[test]
fn dying_between_store_creation_and_header_leaves_vault_not_configured() {
    let temp = tempfile::tempdir().unwrap();
    let remote = MemoryRemote::new();
    let (header, _, recovery) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let data = temp.path().join("data");
    let open = || {
        Vault::open_with_remote(
            data.to_str().unwrap().to_owned(),
            temp.path().join("cache").to_str().unwrap().to_owned(),
            Box::new(remote.clone()),
        )
        .unwrap()
    };
    let vault = open();
    vault
        .configure("memory".into(), "test credential".into(), "dev".into())
        .unwrap();
    assert!(!data.join("store.db").exists());
    *FAIL_BEFORE_HEADER.lock().unwrap() = Some(fs::canonicalize(&data).unwrap());
    assert!(matches!(
        vault.unlock_with_recovery_key(recovery.to_text().to_string()),
        Err(SsyncError::Io(_))
    ));
    assert!(data.join("store.db").exists());
    assert!(!data.join("header").exists());
    assert_eq!(vault.state(), VaultState::Locked);
    drop(vault); // the process "dies" here
    let vault = open();
    assert_eq!(vault.state(), VaultState::NotConfigured);
    assert_eq!(
        vault.unlock_with_recovery_key(recovery.to_text().to_string()),
        Err(SsyncError::NotConfigured)
    );
    assert!(data.join("store.db").exists(), "open deletes nothing");
    vault
        .configure("memory".into(), "test credential".into(), "dev".into())
        .unwrap();
    assert!(
        !data.join("store.db").exists(),
        "configure removes the leftover"
    );
    vault
        .unlock_with_recovery_key(recovery.to_text().to_string())
        .unwrap();
    assert!(data.join("store.db").exists() && data.join("header").exists());
    assert_eq!(vault.state(), VaultState::Unlocked);
    drop(vault);
    assert_eq!(open().state(), VaultState::Locked);
}

const GC_JOURNAL_PATH: &str = "SSYNC_TEST_GC_JOURNAL_PATH";
const GC_JOURNAL_KEY: &str = "SSYNC_TEST_GC_JOURNAL_KEY";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Child half of `hot_rollback_journal_is_recovered_before_the_read_only_pending_read`:
/// opens the scoped journal writable, begins a write that copies the declaration
/// page into the rollback journal and keeps writing until the page cache spills
/// — the point at which SQLite syncs the journal (its header gains the real
/// magic and the database pages start moving). It announces that point and then
/// never commits, rolls back or closes; the parent kills this process instead.
#[test]
fn hold_gc_journal_write_open() {
    let (Some(path), Ok(key)) = (
        std::env::var_os(GC_JOURNAL_PATH),
        std::env::var(GC_JOURNAL_KEY),
    ) else {
        return;
    };
    let mut bytes = [0u8; 32];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&key[2 * i..2 * i + 2], 16).unwrap();
    }
    let db = crate::open_encrypted(
        Path::new(&path),
        &LocalKey::from_bytes(&bytes),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .unwrap()
    .unwrap();
    // A tiny cache so the spill (and with it the journal sync) comes early.
    db.execute_batch(
        "PRAGMA cache_size=8; BEGIN IMMEDIATE; UPDATE gc_decl SET sealed = 1; \
         CREATE TABLE gc_spill(x BLOB);",
    )
    .unwrap();
    let hot = PathBuf::from(format!("{}-journal", path.display()));
    let mut synced = false;
    for _ in 0..64 {
        db.execute(
            "INSERT INTO gc_spill SELECT randomblob(12000) FROM \
             (WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i < 64) SELECT i FROM s)",
            [],
        )
        .unwrap();
        // The header magic is written by the first journal sync.
        if fs::read(&hot).unwrap()[0] != 0 {
            synced = true;
            break;
        }
    }
    assert!(
        synced,
        "the journal was never synced; the cache never spilled"
    );
    println!(
        "GC_JOURNAL_HOT {} {}",
        hot.display(),
        hot.metadata().unwrap().len()
    );
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

/// A crash between a journal write and its commit leaves a hot rollback
/// journal. The pending read used to open the journal read-only, which cannot
/// roll a hot journal back: pending, retry and forget were all stranded until
/// the user deleted the file by hand. Recovery runs first, with the scoped key
/// and the identity check, so the original declaration is readable again.
#[test]
fn hot_rollback_journal_is_recovered_before_the_read_only_pending_read() {
    use ssync_net::{GcMode, RemoteError, StorageFeatures};
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
    };
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    remote.set_storage_features(Some(StorageFeatures {
        checkpoint: true,
        max_checkpoint_bytes: Some(16 * 1024 * 1024),
        gc: Some(GcMode::Plan),
    }));
    let (h, _, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&h.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote.clone())).unwrap();
    v.configure("memory".into(), "token".into(), "d".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    v.sync_now().unwrap();

    // Freeze a declaration whose create reply is lost in flight.
    // An injected remote is not retried, so one failure is one lost reply.
    remote.fail_after(2, 1, RemoteError::Network("create reply lost".into()));
    assert!(matches!(v.gc_declare(), Err(SsyncError::Network(_))));
    let pending = v.gc_declare_pending().unwrap().expect("frozen declaration");
    let (path, key) = v.gc_journal_for_test().unwrap();
    // SQLite's rollback sidecar: the full database name plus `-journal`.
    let hot = PathBuf::from(format!("{}-journal", path.display()));
    assert!(!hot.exists(), "a settled connection leaves no journal");
    let before = fs::read(&path).unwrap();

    // A different process dies mid-write, after the page reached the journal.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::hold_gc_journal_write_open",
            "--nocapture",
        ])
        .env(GC_JOURNAL_PATH, &path)
        .env(GC_JOURNAL_KEY, hex(key.as_bytes()))
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let lines = BufReader::new(child.stdout.take().unwrap());
    let mut announced = false;
    for line in lines.lines() {
        let line = line.unwrap();
        if line.starts_with("GC_JOURNAL_HOT") {
            println!("{line}");
            announced = true;
            break;
        }
    }
    assert!(announced, "the child reached its open write");
    assert!(hot.metadata().unwrap().len() > 0, "the journal is on disk");
    child.kill().unwrap();
    child.wait().unwrap();
    assert_ne!(
        fs::read(&hot).unwrap()[0],
        0,
        "the journal header is committed"
    );
    assert_ne!(
        fs::read(&path).unwrap(),
        before,
        "database pages had started moving"
    );

    // The precondition this test exists for: a read-only open cannot play the
    // hot journal back, so the plain schema read fails.
    let plain =
        crate::open_encrypted(&path, &key, OpenFlags::SQLITE_OPEN_READ_ONLY).and_then(|db| {
            db.ok_or(SsyncError::Corrupt("journal identity".into()))?
                .query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
                    r.get::<_, i64>(0)
                })
                .map_err(|e| SsyncError::Io(e.to_string()))
        });
    assert!(plain.is_err(), "read-only open on a hot journal: {plain:?}");
    assert!(
        hot.exists(),
        "the refused read-only open leaves the journal in place"
    );

    // Recovery precedes the read-only open; the original identity survives and
    // still settles. No GC call is made by either pending or the recovery.
    let gc_calls = |k: ssync_net::CallKind| remote.call_count(k);
    let (creates, seals) = (
        gc_calls(ssync_net::CallKind::GcCreate),
        gc_calls(ssync_net::CallKind::GcSeal),
    );
    let shown = v
        .gc_declare_pending()
        .unwrap()
        .expect("recovered declaration");
    assert_eq!(shown, pending);
    assert_eq!(gc_calls(ssync_net::CallKind::GcCreate), creates);
    assert_eq!(gc_calls(ssync_net::CallKind::GcSeal), seals);
    assert!(!hot.exists(), "recovery removed the rolled-back journal");
    let GcInspection::Done(report) = v.gc_declare_retry_if_current(pending).unwrap() else {
        panic!("expected the recovered declaration to settle")
    };
    assert!(!report.request_id.is_empty());
    assert_eq!(v.gc_declare_pending().unwrap(), None);
}

thread_local! {
    static FAIL_SYNC_DIR: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn maybe_fail_sync_dir(path: &Path) -> Result<()> {
    let should_fail = FAIL_SYNC_DIR.with(|slot| slot.borrow().as_deref() == Some(path));
    if should_fail {
        return Err(SsyncError::Io("injected sync_dir failure".into()));
    }
    Ok(())
}

struct FailSyncDirGuard;

impl FailSyncDirGuard {
    fn arm(path: &Path) -> Self {
        FAIL_SYNC_DIR.with(|slot| {
            *slot.borrow_mut() = Some(path.to_path_buf());
        });
        Self
    }
}

impl Drop for FailSyncDirGuard {
    fn drop(&mut self) {
        FAIL_SYNC_DIR.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

#[test]
fn reset_clears_configured_when_sync_dir_fails_after_header_unlink() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let remote = MemoryRemote::new();
    let (header, _, recovery) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
    v.configure("memory".into(), "token".into(), "mac".into())
        .unwrap();
    v.unlock_with_recovery_key(recovery.to_text().to_string())
        .unwrap();
    assert_eq!(v.state(), VaultState::Unlocked);
    assert!(dir.path().join(HEADER).exists());

    let canonical_dir = fs::canonicalize(dir.path()).unwrap();
    let _guard = FailSyncDirGuard::arm(&canonical_dir);
    let err = v.reset().unwrap_err();
    match err {
        SsyncError::Io(msg) => assert!(
            msg.contains("injected sync_dir failure"),
            "original sync_dir error must be preserved: {msg}"
        ),
        other => panic!("expected Io error from sync_dir, got {other:?}"),
    }
    assert!(
        !dir.path().join(HEADER).exists(),
        "header must have been unlinked before sync_dir failed"
    );
    assert_eq!(
        v.state(),
        VaultState::NotConfigured,
        "vault state must reflect unlinked header even when sync_dir fails"
    );
}

#[test]
fn reset_preserves_configured_when_header_unlink_fails() {
    use std::os::unix::fs::PermissionsExt;

    // Non-root execution is required for meaningful coverage: 0o555 directory
    // permissions only block unlink for non-root users.
    let uid_out = std::process::Command::new("id")
        .arg("-u")
        .output()
        .expect("failed to execute `id -u` to verify non-root effective UID");
    assert!(
        uid_out.status.success(),
        "`id -u` failed with status {:?}: {}",
        uid_out.status.code(),
        String::from_utf8_lossy(&uid_out.stderr)
    );
    let uid_str = String::from_utf8_lossy(&uid_out.stdout);
    let uid: u32 = uid_str
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("unexpected `id -u` output {uid_str:?}: {e}"));
    if uid == 0 {
        return;
    }

    struct ModeGuard {
        path: std::path::PathBuf,
        mode: u32,
    }
    impl Drop for ModeGuard {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let remote = MemoryRemote::new();
    let (header, _, recovery) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
    v.configure("memory".into(), "token".into(), "mac".into())
        .unwrap();
    v.unlock_with_recovery_key(recovery.to_text().to_string())
        .unwrap();
    assert_eq!(v.state(), VaultState::Unlocked);
    assert!(dir.path().join(HEADER).exists());

    // Note: 0o555 directory permissions only block unlink for non-root users.
    let orig_mode = fs::metadata(dir.path()).unwrap().permissions().mode();
    let _mode_guard = ModeGuard {
        path: dir.path().to_path_buf(),
        mode: orig_mode,
    };
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
    let res = v.reset();
    drop(_mode_guard);

    assert!(
        matches!(res, Err(SsyncError::Io(_))),
        "reset must fail when header unlink is denied: {res:?}"
    );
    assert!(
        dir.path().join(HEADER).exists(),
        "header must still exist when unlink failed"
    );
    assert_eq!(
        v.state(),
        VaultState::Locked,
        "vault must remain Locked when header unlink failed"
    );
}

/// C2 item 2: a lock that lands after the Running write commits ends
/// `run_exports` at the `?` after `set_state(Running)` (driver.rs:148-153),
/// before any reset attempt. The cleanup diagnostic must still describe this
/// run, not an older one.
#[test]
fn c2_export_lock_after_running_commit_records_cleanup_diagnostic() {
    use rusqlite::hooks::{Action, Wal};
    use ssync_format::{FileKey, record::FileInfo};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::{sync::mpsc, thread, time::Duration};
    struct Quiet;
    impl TransferProgress for Quiet {
        fn on_progress(&self, _: u64, _: u64) {}
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("vault");
    fs::create_dir(&dir).unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    let dir = dir.display().to_string();
    let remote = MemoryRemote::new();
    let (header, mk, rk) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote.clone())).unwrap();
    v.configure("test".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let key = FileKey::generate().unwrap();
    let blob = ssync_format::seal_chunk(&key, 0, 1, 65536, b"x").unwrap();
    let hash = ssync_format::blob_id(&blob);
    remote.put_blob(&hash, &blob).unwrap();
    let id = random_id().unwrap();
    let file = PutNode {
        id: id.to_vec(),
        parent_id: vec![0; 16],
        name: "a.txt".into(),
        kind: 2,
        file: Some(FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size: 1,
            chunk_size: 65536,
            chunk_ids: hash.to_vec(),
            content_hash: ssync_format::content_hash(b"x").to_vec(),
            file_key: key.as_bytes().to_vec(),
            media: None,
            thumb: None,
         chunk_lengths: Vec::new() }),
        ..Default::default()
    };
    let rid = random_id().unwrap();
    let rec = LogRecord {
        device_id: id.to_vec(),
        device_counter: 1,
        ops: vec![Op::put(file)],
        ..Default::default()
    };
    remote
        .append_log(
            &rid,
            &seal_record(&mk.log_key(), header.vault_id(), &rid, &rec).unwrap(),
            None,
        )
        .unwrap();
    v.sync_now().unwrap();
    let job = v
        .export_enqueue_file(hex::encode(id), out.display().to_string(), None)
        .unwrap();
    // A diagnostic left by an earlier interrupted run.
    v.record_queue_cleanup_failure(
        QueueKind::Export,
        &SsyncError::Cancelled,
        &SsyncError::Io("earlier".into()),
    );

    // Hold the writer right after the first export_jobs commit (Running).
    let touched = Arc::new(AtomicBool::new(false));
    let t = touched.clone();
    let (commit, committed) = mpsc::channel();
    let (release, resume) = mpsc::channel::<()>();
    let mut cut = Some((commit, resume));
    {
        let mut g = v.unlocked().unwrap();
        g.db.update_hook(Some(move |a: Action, _: &str, table: &str, _: i64| {
            if a == Action::SQLITE_UPDATE && table == "export_jobs" {
                t.store(true, Ordering::Release);
            }
        }))
        .unwrap();
        g.db.wal_hook(Some(move |_: &mut Wal, _: i32| {
            if touched.load(Ordering::Acquire)
                && let Some((commit, resume)) = cut.take()
            {
                commit.send(()).unwrap();
                // Bounded: a coordinator that panics before `release.send`
                // must not hang the writer, and with it the scoped join.
                let _ = resume.recv_timeout(Duration::from_secs(30));
            }
            Ok(())
        }))
        .unwrap();
    }
    let res = thread::scope(|s| {
        let worker = s.spawn(|| v.export_run_queue(1, &Quiet, &CancelToken::new()));
        committed.recv_timeout(Duration::from_secs(10)).unwrap();
        let locker = s.spawn(|| v.lock());
        // Proceed only once lock has retired the session (it then joins the writer).
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while v.inner.lock().unwrap().session.is_some() {
            assert!(std::time::Instant::now() < deadline, "lock did not retire");
            thread::sleep(Duration::from_millis(1));
        }
        release.send(()).unwrap();
        locker.join().unwrap().unwrap();
        worker.join().unwrap()
    });
    assert_eq!(res, Err(SsyncError::Locked));
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let listed = v.export_list(0, 10).unwrap();
    assert_eq!((listed[0].id, listed[0].state), (job, TransferState::Running));
    eprintln!(
        "c2-window: res={res:?} state={:?} diagnostic={:?}",
        listed[0].state,
        v.last_queue_cleanup_diagnostic(QueueKind::Export)
    );
    assert_eq!(
        v.last_queue_cleanup_diagnostic(QueueKind::Export),
        Some(QueueCleanupDiagnostic {
            queue: QueueKind::Export,
            cleanup_error: CleanupFailureKind::Locked,
            primary_cancelled: false,
        }),
        "exit after Running left an earlier run's diagnostic in place"
    );
    assert_eq!(v.export_run_queue(1, &Quiet, &CancelToken::new()), Ok(1));
    let listed = v.export_list(0, 10).unwrap();
    assert_eq!((listed[0].id, listed[0].state), (job, TransferState::Done));
    assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"x");
    assert_eq!(v.last_queue_cleanup_diagnostic(QueueKind::Export), None);
}

/// C2 finding 3: a session retired by `lock` can finish its interrupted run
/// only after a newer session owns the vault. S1 parks inside `drive_job`
/// holding nothing; the operator locks and re-opens (S2), whose own run has
/// recorded a diagnostic; S1 then fails its cleanup and must neither
/// overwrite S2's diagnostic nor touch S2's rows. The unlocked
/// (no-newer-owner) record case stays covered by
/// `c2_export_lock_after_running_commit_records_cleanup_diagnostic`.
#[test]
fn c2_late_s1_diagnostic_fenced_after_s2_ownership() {
    use ssync_format::{FileKey, record::FileInfo};
    use std::sync::mpsc;
    use std::{sync::Mutex, thread, time::Duration};
    struct Quiet;
    impl TransferProgress for Quiet {
        fn on_progress(&self, _: u64, _: u64) {}
    }
    // Parks the driver once inside `drive_job`, before it touches the queue
    // rows again. Bounded: a failed or timed-out coordinator must not hang
    // this worker.
    struct Parked {
        reached: mpsc::Sender<()>,
        resume: Mutex<Option<mpsc::Receiver<()>>>,
    }
    impl TransferProgress for Parked {
        fn on_progress(&self, _: u64, _: u64) {
            let Some(release) = self.resume.lock().unwrap().take() else {
                return;
            };
            let _ = self.reached.send(());
            let _ = release.recv_timeout(Duration::from_secs(30));
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("vault");
    fs::create_dir(&dir).unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    let dir = dir.display().to_string();
    let remote = MemoryRemote::new();
    let (header, mk, rk) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote.clone())).unwrap();
    v.configure("test".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let key = FileKey::generate().unwrap();
    let blob = ssync_format::seal_chunk(&key, 0, 1, 65536, b"x").unwrap();
    let hash = ssync_format::blob_id(&blob);
    remote.put_blob(&hash, &blob).unwrap();
    let id = random_id().unwrap();
    let file = PutNode {
        id: id.to_vec(),
        parent_id: vec![0; 16],
        name: "a.txt".into(),
        kind: 2,
        file: Some(FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size: 1,
            chunk_size: 65536,
            chunk_ids: hash.to_vec(),
            content_hash: ssync_format::content_hash(b"x").to_vec(),
            file_key: key.as_bytes().to_vec(),
            media: None,
            thumb: None,
         chunk_lengths: Vec::new() }),
        ..Default::default()
    };
    let rid = random_id().unwrap();
    let rec = LogRecord {
        device_id: id.to_vec(),
        device_counter: 1,
        ops: vec![Op::put(file)],
        ..Default::default()
    };
    remote
        .append_log(
            &rid,
            &seal_record(&mk.log_key(), header.vault_id(), &rid, &rec).unwrap(),
            None,
        )
        .unwrap();
    v.sync_now().unwrap();
    let job = v
        .export_enqueue_file(hex::encode(id), out.display().to_string(), None)
        .unwrap();
    let (reached, parked) = mpsc::channel();
    let (release, resume) = mpsc::channel::<()>();
    let progress = Parked {
        reached,
        resume: Mutex::new(Some(resume)),
    };
    let res = thread::scope(|s| {
        let worker = s.spawn(|| v.export_run_queue(1, &progress, &CancelToken::new()));
        parked
            .recv_timeout(Duration::from_secs(10))
            .expect("driver never reached drive_job");
        // Retire S1 and re-open as S2 while S1 holds nothing but its park.
        v.lock().unwrap();
        v.unlock_with_recovery_key(rk.to_text().to_string())
            .unwrap();
        // A diagnostic the newer session's own interrupted run has recorded.
        v.record_queue_cleanup_failure(
            QueueKind::Export,
            &SsyncError::Network("newer session".into()),
            &SsyncError::Io("newer session".into()),
        );
        release.send(()).unwrap();
        worker.join().unwrap()
    });
    assert_eq!(
        res,
        Err(SsyncError::Locked),
        "retired session must surface its primary lock failure, got {res:?}"
    );
    assert_eq!(
        v.last_queue_cleanup_diagnostic(QueueKind::Export),
        Some(QueueCleanupDiagnostic {
            queue: QueueKind::Export,
            cleanup_error: CleanupFailureKind::Io,
            primary_cancelled: false,
        }),
        "a retired session must not overwrite a newer session's diagnostic"
    );
    // S2 still drains the adopted row and clears the slot itself.
    assert_eq!(v.export_run_queue(1, &Quiet, &CancelToken::new()), Ok(1));
    let listed = v.export_list(0, 10).unwrap();
    assert_eq!((listed[0].id, listed[0].state), (job, TransferState::Done));
    assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"x");
    assert_eq!(v.last_queue_cleanup_diagnostic(QueueKind::Export), None);
}

/// C2 finding 3: once a newer session has installed, an older session stays
/// fenced even after that newer session locks and no session is active.
/// S1's late `record` must not overwrite the diagnostic S2 left, and S1's
/// late `clear` must not erase it, while S2 itself — retired last, with no
/// newer owner — keeps full ownership of its slot.
#[test]
fn c2_late_s1_diagnostic_stays_fenced_after_s2_relock() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("vault");
    fs::create_dir(&dir).unwrap();
    let dir = dir.display().to_string();
    let remote = MemoryRemote::new();
    let (header, _mk, rk) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote.clone())).unwrap();
    v.configure("test".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let s1 = v.unlocked().unwrap().request().unwrap();
    // S2 installs, records its own run's diagnostic, then locks.
    v.lock().unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let s2 = v.unlocked().unwrap().request().unwrap();
    v.record_queue_cleanup_failure(
        QueueKind::Export,
        &SsyncError::Network("newer session".into()),
        &SsyncError::Io("newer session".into()),
    );
    v.lock().unwrap();
    // S1 resumes late, after S2 has locked: fenced forever once S2 installed.
    v.record_queue_cleanup_failure_owned(
        &s1,
        QueueKind::Export,
        &SsyncError::Cancelled,
        &SsyncError::Locked,
    );
    let s2_diagnostic = Some(QueueCleanupDiagnostic {
        queue: QueueKind::Export,
        cleanup_error: CleanupFailureKind::Io,
        primary_cancelled: false,
    });
    assert_eq!(
        v.last_queue_cleanup_diagnostic(QueueKind::Export),
        s2_diagnostic,
        "a session fenced by a newer owner must not overwrite its diagnostic"
    );
    v.clear_queue_cleanup_diagnostic_owned(&s1, QueueKind::Export);
    assert_eq!(
        v.last_queue_cleanup_diagnostic(QueueKind::Export),
        s2_diagnostic,
        "a session fenced by a newer owner must not erase its diagnostic"
    );
    // S2 retired last with no newer owner: still owns the slot, across the
    // epoch bump `lock` made since its request was taken.
    v.record_queue_cleanup_failure_owned(
        &s2,
        QueueKind::Export,
        &SsyncError::Locked,
        &SsyncError::Locked,
    );
    assert_eq!(
        v.last_queue_cleanup_diagnostic(QueueKind::Export),
        Some(QueueCleanupDiagnostic {
            queue: QueueKind::Export,
            cleanup_error: CleanupFailureKind::Locked,
            primary_cancelled: false,
        }),
        "a retired session with no newer owner keeps diagnostic ownership"
    );
    v.clear_queue_cleanup_diagnostic_owned(&s2, QueueKind::Export);
    assert_eq!(v.last_queue_cleanup_diagnostic(QueueKind::Export), None);
}

/// C2 finding 3: `reset` must end diagnostic ownership for good. A late
/// driver of the pre-reset session can neither resurrect a diagnostic into
/// the reset vault nor erase what a later owner left.
#[test]
fn c2_late_s1_diagnostic_fenced_after_reset() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("vault");
    fs::create_dir(&dir).unwrap();
    let dir = dir.display().to_string();
    let remote = MemoryRemote::new();
    let (header, _mk, rk) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote.clone())).unwrap();
    v.configure("test".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let s1 = v.unlocked().unwrap().request().unwrap();
    v.lock().unwrap();
    v.reset().unwrap();
    v.record_queue_cleanup_failure_owned(
        &s1,
        QueueKind::Export,
        &SsyncError::Cancelled,
        &SsyncError::Locked,
    );
    assert_eq!(
        v.last_queue_cleanup_diagnostic(QueueKind::Export),
        None,
        "a reset must not let a pre-reset session record a diagnostic"
    );
    v.clear_queue_cleanup_diagnostic_owned(&s1, QueueKind::Export);
    assert_eq!(v.last_queue_cleanup_diagnostic(QueueKind::Export), None);
}

/// C2 finding 3: a same-session epoch change (`configure` bumps the epoch
/// without replacing the session) must not strip the live driver of its
/// diagnostic ownership.
#[test]
fn c2_cleanup_diagnostic_survives_same_session_epoch_bump() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("vault");
    fs::create_dir(&dir).unwrap();
    let dir = dir.display().to_string();
    let remote = MemoryRemote::new();
    let (header, _mk, rk) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote.clone())).unwrap();
    v.configure("test".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let s1 = v.unlocked().unwrap().request().unwrap();
    v.configure("test2".into(), "token2".into(), "dev2".into())
        .unwrap();
    v.record_queue_cleanup_failure_owned(
        &s1,
        QueueKind::Export,
        &SsyncError::Cancelled,
        &SsyncError::Locked,
    );
    assert_eq!(
        v.last_queue_cleanup_diagnostic(QueueKind::Export),
        Some(QueueCleanupDiagnostic {
            queue: QueueKind::Export,
            cleanup_error: CleanupFailureKind::Locked,
            primary_cancelled: true,
        }),
        "the same session across an epoch change keeps diagnostic ownership"
    );
    v.clear_queue_cleanup_diagnostic_owned(&s1, QueueKind::Export);
    assert_eq!(v.last_queue_cleanup_diagnostic(QueueKind::Export), None);
}

/// Vault with `a.txt` in the root and `b.txt` under folder `f`, each one byte
/// `x`. Returns `(tempdir, vault, out, a, b, f)`.
fn c2_terminal_vault() -> (
    tempfile::TempDir,
    Vault,
    std::path::PathBuf,
    ssync_format::Id,
    ssync_format::Id,
    ssync_format::Id,
) {
    use ssync_format::{FileKey, record::FileInfo};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("vault");
    fs::create_dir(&dir).unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    let dir = dir.display().to_string();
    let remote = MemoryRemote::new();
    let (header, mk, rk) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote.clone())).unwrap();
    v.configure("test".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();
    let key = FileKey::generate().unwrap();
    let blob = ssync_format::seal_chunk(&key, 0, 1, 65536, b"x").unwrap();
    let hash = ssync_format::blob_id(&blob);
    remote.put_blob(&hash, &blob).unwrap();
    let (a, b, f) = (
        random_id().unwrap(),
        random_id().unwrap(),
        random_id().unwrap(),
    );
    let file = |id: ssync_format::Id, parent: Vec<u8>, name: &str| {
        Op::put(PutNode {
            id: id.to_vec(),
            parent_id: parent,
            name: name.into(),
            kind: 2,
            file: Some(FileInfo {
                format_version: 0,
                key_slots: Vec::new(),
                chunk_key_slots: Vec::new(),
                size: 1,
                chunk_size: 65536,
                chunk_ids: hash.to_vec(),
                content_hash: ssync_format::content_hash(b"x").to_vec(),
                file_key: key.as_bytes().to_vec(),
                media: None,
                thumb: None,
             chunk_lengths: Vec::new() }),
            ..Default::default()
        })
    };
    let rid = random_id().unwrap();
    let rec = LogRecord {
        device_id: a.to_vec(),
        device_counter: 1,
        ops: vec![
            Op::put(PutNode {
                id: f.to_vec(),
                parent_id: vec![0; 16],
                name: "f".into(),
                kind: 1,
                ..Default::default()
            }),
            file(a, vec![0; 16], "a.txt"),
            file(b, f.to_vec(), "b.txt"),
        ],
        ..Default::default()
    };
    remote
        .append_log(
            &rid,
            &seal_record(&mk.log_key(), header.vault_id(), &rid, &rec).unwrap(),
            None,
        )
        .unwrap();
    v.sync_now().unwrap();
    (tmp, v, out, a, b, f)
}

/// SQLite refuses exactly the `Running -> to` job transition, before commit.
fn c2_terminal_cut(v: &Vault, to: i64) {
    v.unlocked()
        .unwrap()
        .db
        .execute_batch(&format!(
            "CREATE TEMP TRIGGER c2_cut BEFORE UPDATE OF state ON main.export_jobs \
         WHEN OLD.state=1 AND NEW.state={to} BEGIN SELECT RAISE(ABORT,'c2 cut'); END;"
        ))
        .unwrap();
}

fn c2_is_cut(res: &Result<u32>) -> bool {
    matches!(res, Err(SsyncError::Io(m)) if m.contains("c2 cut"))
}

/// C2 finding 4b: `Fail::Job` whose `Running -> Failed` write is refused
/// before commit. The row must not stay `Running` behind a stale diagnostic.
#[test]
fn c2_export_failed_write_refused_before_commit_requeues() {
    struct Quiet;
    impl TransferProgress for Quiet {
        fn on_progress(&self, _: u64, _: u64) {}
    }
    let (_tmp, v, out, a, _, _) = c2_terminal_vault();
    let job = v
        .export_enqueue_file(hex::encode(a), out.display().to_string(), None)
        .unwrap();
    // A vanished destination fails this job only (`Fail::Job`).
    fs::remove_dir(&out).unwrap();
    v.record_queue_cleanup_failure(
        QueueKind::Export,
        &SsyncError::Cancelled,
        &SsyncError::Locked,
    );
    c2_terminal_cut(&v, 3);
    let res = v.export_run_queue(1, &Quiet, &CancelToken::new());
    let state = v.export_list(0, 10).unwrap()[0].state;
    let diagnostic = v.last_queue_cleanup_diagnostic(QueueKind::Export);
    eprintln!("c2-4b: res={res:?} state={state:?} diagnostic={diagnostic:?}");
    assert!(c2_is_cut(&res), "primary error must be the refused write");
    assert_eq!(
        (state, diagnostic),
        (TransferState::Queued, None),
        "refused Running -> Failed left the row Running behind a stale diagnostic"
    );
    // The refusal gone, the same job fails terminally and is never requeued.
    v.unlocked()
        .unwrap()
        .db
        .execute_batch("DROP TRIGGER c2_cut")
        .unwrap();
    assert_eq!(v.export_run_queue(1, &Quiet, &CancelToken::new()), Ok(0));
    let listed = v.export_list(0, 10).unwrap();
    assert_eq!(
        (listed[0].id, listed[0].state),
        (job, TransferState::Failed)
    );
    assert_eq!(v.last_queue_cleanup_diagnostic(QueueKind::Export), None);
}

/// C2 finding 4c: a real `Fail::Yield` (second ready job, focus moved onto it
/// mid-run) whose `Running -> Queued` write is refused before commit. The
/// reset is refused the same way, so the diagnostic must describe this run.
#[test]
fn c2_export_yield_write_refused_before_commit_records_cleanup_diagnostic() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Quiet;
    impl TransferProgress for Quiet {
        fn on_progress(&self, _: u64, _: u64) {}
    }
    /// Moves focus onto the other job's folder at the first progress report,
    /// on the driver thread, between two of its yield boundaries.
    struct Refocus<'a>(&'a Vault, ssync_format::Id, AtomicBool);
    impl TransferProgress for Refocus<'_> {
        fn on_progress(&self, _: u64, _: u64) {
            if !self.2.swap(true, Ordering::AcqRel) {
                self.0.set_active_folder(Some(self.1)).unwrap();
            }
        }
    }
    let (_tmp, v, out, a, b, f) = c2_terminal_vault();
    let dest = out.display().to_string();
    let first = v
        .export_enqueue_file(hex::encode(a), dest.clone(), None)
        .unwrap();
    let second = v.export_enqueue_file(hex::encode(b), dest, None).unwrap();
    v.record_queue_cleanup_failure(
        QueueKind::Export,
        &SsyncError::Cancelled,
        &SsyncError::Locked,
    );
    c2_terminal_cut(&v, 0);
    let refocus = Refocus(&v, f, AtomicBool::new(false));
    let res = v.export_run_queue(2, &refocus, &CancelToken::new());
    let states: Vec<_> = v
        .export_list(0, 10)
        .unwrap()
        .iter()
        .map(|j| (j.id, j.state))
        .collect();
    let diagnostic = v.last_queue_cleanup_diagnostic(QueueKind::Export);
    eprintln!(
        "c2-4c: res={res:?} states={states:?} focus={:?} diagnostic={diagnostic:?}",
        v.active_folder().unwrap() == Some(f)
    );
    // Only the yield arm makes a refused `Running -> Queued` the primary error
    // with nothing exported: the older job was Running, the focused one waits.
    assert!(refocus.2.load(Ordering::Acquire), "focus never moved");
    assert_eq!(v.active_folder().unwrap(), Some(f));
    assert!(
        c2_is_cut(&res),
        "primary error must be the refused yield write"
    );
    assert!(
        states.contains(&(first, TransferState::Running)),
        "{states:?}"
    );
    assert!(
        states.contains(&(second, TransferState::Queued)),
        "{states:?}"
    );
    assert!(!out.join("a.txt").exists() && !out.join("b.txt").exists());
    assert_eq!(
        diagnostic,
        Some(QueueCleanupDiagnostic {
            queue: QueueKind::Export,
            cleanup_error: CleanupFailureKind::Io,
            primary_cancelled: false,
        }),
        "refused yield left an earlier run's diagnostic in place"
    );
    v.unlocked()
        .unwrap()
        .db
        .execute_batch("DROP TRIGGER c2_cut")
        .unwrap();
    assert_eq!(v.export_run_queue(2, &Quiet, &CancelToken::new()), Ok(2));
    assert!(
        v.export_list(0, 10)
            .unwrap()
            .iter()
            .all(|j| j.state == TransferState::Done)
    );
    assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"x");
    assert_eq!(fs::read(out.join("b.txt")).unwrap(), b"x");
    assert_eq!(v.last_queue_cleanup_diagnostic(QueueKind::Export), None);
}

#[test]
fn c2_export_lock_after_failed_commit_preserves_state_and_clears_diagnostic() {
    use rusqlite::hooks::{Action, Wal};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::{sync::mpsc, thread, time::Duration};

    struct Quiet;
    impl TransferProgress for Quiet {
        fn on_progress(&self, _: u64, _: u64) {}
    }
    let (_tmp, v, out, a, _, _) = c2_terminal_vault();
    let job = v
        .export_enqueue_file(hex::encode(a), out.display().to_string(), None)
        .unwrap();
    fs::remove_dir(out).unwrap();
    v.record_queue_cleanup_failure(
        QueueKind::Export,
        &SsyncError::Cancelled,
        &SsyncError::Locked,
    );

    let updates = Arc::new(AtomicUsize::new(0));
    let count = updates.clone();
    let (commit, committed) = mpsc::channel();
    let (release, resume) = mpsc::channel::<()>();
    {
        let mut g = v.unlocked().unwrap();
        g.db.update_hook(Some(move |a: Action, _: &str, table: &str, _: i64| {
            if a == Action::SQLITE_UPDATE && table == "export_jobs" {
                count.fetch_add(1, Ordering::Release);
            }
        }))
        .unwrap();
        g.db.wal_hook(Some(move |_: &mut Wal, _: i32| {
            if updates.load(Ordering::Acquire) == 2 {
                let _ = commit.send(());
                let _ = resume.recv_timeout(Duration::from_secs(30));
            }
            Ok(())
        }))
        .unwrap();
    }
    let res = thread::scope(|s| {
        let worker = s.spawn(|| v.export_run_queue(1, &Quiet, &CancelToken::new()));
        committed.recv_timeout(Duration::from_secs(10)).unwrap();
        let locker = s.spawn(|| v.lock());
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while v.inner.lock().unwrap().session.is_some() {
            assert!(std::time::Instant::now() < deadline, "lock did not retire");
            thread::sleep(Duration::from_millis(1));
        }
        release.send(()).unwrap();
        locker.join().unwrap().unwrap();
        worker.join().unwrap()
    });
    assert_eq!(res, Err(SsyncError::Locked));
    assert_eq!(v.last_queue_cleanup_diagnostic(QueueKind::Export), None);
    v.unlock_with_password("test".into()).unwrap();
    let listed = v.export_list(0, 10).unwrap();
    assert_eq!(
        (listed[0].id, listed[0].state),
        (job, TransferState::Failed)
    );
}

#[test]
fn unlock_defers_full_shard_walk_and_parallel_reconcile_checks_shards() {
    use ssync_format::{self as fmt, record::FileInfo};
    use std::time::Instant;

    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let cache = tmp.path().join("cache");
    let remote = MemoryRemote::new();
    let (header, mk, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let open = || {
        Vault::open_with_remote(
            data.display().to_string(),
            cache.display().to_string(),
            Box::new(remote.clone()),
        )
        .unwrap()
    };

    let v = open();
    v.configure("memory".into(), "token".into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();

    // Populate 512 distinct offline files spanning many shards and pin ROOT_ID.
    let mut ops = Vec::with_capacity(512);
    let mut hashes = Vec::with_capacity(512);
    for i in 1..=512u32 {
        let mut node_id = [0u8; 16];
        node_id[..4].copy_from_slice(&i.to_be_bytes());
        let plain = format!("offline-payload-{i:05}");
        let fk = fmt::FileKey::generate().unwrap();
        let cs = fmt::blob::MIN_CHUNK_SIZE;
        let cipher = fmt::seal_chunk(&fk, 0, plain.len() as u64, cs, plain.as_bytes()).unwrap();
        let hash = fmt::blob_id(&cipher);
        remote.put_blob(&hash, &cipher).unwrap();
        hashes.push((node_id, hash, cipher.len() as u64));
        ops.push(Op::put(PutNode {
            id: node_id.to_vec(),
            parent_id: fmt::ROOT_ID.to_vec(),
            name: format!("file-{i:05}.bin"),
            kind: fmt::NodeKind::File as i32,
            file: Some(FileInfo {
                format_version: 0,
                key_slots: Vec::new(),
                chunk_key_slots: Vec::new(),
                size: plain.len() as u64,
                content_hash: fmt::content_hash(plain.as_bytes()).to_vec(),
                file_key: fk.as_bytes().to_vec(),
                chunk_size: cs,
                chunk_ids: hash.to_vec(),
                thumb: None,
                media: None,
                chunk_lengths: Vec::new(),
            }),
            ..Default::default()
        }));
    }
    let rid = fmt::random_id().unwrap();
    let rec = LogRecord {
        device_id: rid.to_vec(),
        device_counter: 1,
        ops,
        ..Default::default()
    };
    remote
        .append_log(
            &rid,
            &seal_record(&mk.log_key(), header.vault_id(), &rid, &rec).unwrap(),
            None,
        )
        .unwrap();

    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    while !v.pin_download_step(16 << 20).unwrap().done {}
    let expected_pinned: u64 = hashes.iter().map(|(_, _, len)| *len).sum();
    assert_eq!(v.storage_stats().unwrap().pinned_bytes, expected_pinned);

    let session_key = v.export_session_key().unwrap();
    v.lock().unwrap();
    drop(v);

    // Cold reopen + unlock must return without walking cached shard contents (0 walks),
    // leaving browsing and offline file reads immediately responsive.
    let v = open();
    let started = Instant::now();
    v.unlock_with_session_key(session_key.clone()).unwrap();
    let unlock_elapsed = started.elapsed();
    assert_eq!(
        v.unlocked().unwrap().inventory.1,
        0,
        "unlock walked shard contents synchronously instead of deferring reconciliation"
    );
    assert!(
        unlock_elapsed.as_secs() < 2,
        "offline unlock took unexpectedly long: {unlock_elapsed:?}"
    );
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 512);
    assert_eq!(
        v.cached_storage_stats().unwrap().pinned_bytes,
        expected_pinned
    );
    assert_eq!(
        v.read_file(hex::encode(hashes[0].0), 0, 21).unwrap(),
        b"offline-payload-00001"
    );
    assert_eq!(v.unlocked().unwrap().inventory.1, 0);

    // First physical inventory reconciles all 256 shards in parallel; repeat calls walk 0.
    assert_eq!(v.storage_stats().unwrap().pinned_bytes, expected_pinned);
    assert_eq!(v.unlocked().unwrap().inventory.1, 256);
    assert!(v.pin_download_step(0).unwrap().done);
    assert_eq!(v.unlocked().unwrap().inventory.1, 256);

    // External purge of one cached blob while locked must walk only that 1 shard
    // DURING unlock, immediately updating get_node().local, folder_stats, and cached_storage_stats.
    v.lock().unwrap();
    let (victim_node, victim_hash, victim_len) = hashes[0];
    let hex_name = hex::encode(victim_hash);
    let victim_path = cache.join("blobs").join(&hex_name[..2]).join(&hex_name);
    fs::remove_file(&victim_path).unwrap();

    v.unlock_with_session_key(session_key.clone()).unwrap();
    assert_eq!(
        v.unlocked().unwrap().inventory.1,
        1,
        "unlock should reconcile only the 1 externally modified shard"
    );
    assert_eq!(
        v.get_node(hex::encode(victim_node)).unwrap().local,
        LocalState::None
    );
    assert_eq!(
        v.cached_storage_stats().unwrap().pinned_bytes,
        expected_pinned - victim_len
    );
    assert_eq!(
        v.storage_stats().unwrap().pinned_bytes,
        expected_pinned - victim_len
    );
    assert_eq!(v.unlocked().unwrap().inventory.1, 256);
    assert_eq!(v.pin_download_step(0).unwrap().remaining_files, 1);
    assert!(v.pin_download_step(16 << 20).unwrap().done);
    assert_eq!(v.storage_stats().unwrap().pinned_bytes, expected_pinned);
    v.lock().unwrap();

    // Next unlock after re-downloading the missing pin once again walks 0 shards.
    v.unlock_with_session_key(session_key).unwrap();
    assert_eq!(v.unlocked().unwrap().inventory.1, 0);
    assert_eq!(
        v.cached_storage_stats().unwrap().pinned_bytes,
        expected_pinned
    );
}

#[test]
fn version_blobs_repair_marks_store_and_does_not_poison_after_partial_repair() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().display().to_string();
    let remote = MemoryRemote::new();
    let (header, mk, rk) = VaultHeader::create("pw").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();

    let v = Vault::open_with_remote(dir.clone(), dir.clone(), Box::new(remote.clone())).unwrap();
    v.configure("http://127.0.0.1:9".into(), "x".repeat(32), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(rk.to_text().to_string())
        .unwrap();

    // Fresh vault unlock already marks blobs_repaired = 1 so initial sync needs no O(N) rescan.
    let initial_repaired: i32 = v
        .unlocked()
        .unwrap()
        .db
        .query_row(
            "SELECT blobs_repaired FROM version_index_state WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(initial_repaired, 1);

    struct Bytes(Vec<u8>);
    impl crate::ByteSource for Bytes {
        fn len(&self) -> Result<u64> {
            Ok(self.0.len() as u64)
        }
        fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
            let s = (offset as usize).min(self.0.len());
            let e = s.saturating_add(len as usize).min(self.0.len());
            Ok(self.0[s..e].to_vec())
        }
    }
    struct Noop;
    impl crate::TransferProgress for Noop {
        fn on_progress(&self, _: u64, _: u64) {}
    }

    let mut doc_id = String::new();
    for (i, body) in [(1i64, &b"hello"[..]), (2i64, &b"world!"[..])] {
        doc_id = v
            .upload_stream(
                crate::UploadRequest {
                    parent_id: ROOT_ID.into(),
                    name: "doc.txt".into(),
                    mime: "text/plain".into(),
                    size: body.len() as u64,
                    mtime_ms: i * 1000,
                    taken_at_ms: 0,
                    width: 0,
                    height: 0,
                    duration_ms: 0,
                    thumb: None,
                    conflict_policy: crate::ConflictPolicy::Overwrite,
                },
                &Bytes(body.to_vec()),
                &Noop,
                &CancelToken::new(),
            )
            .unwrap()
            .node
            .id;
    }
    assert_eq!(v.list_node_versions(doc_id.clone()).unwrap().len(), 2);
    let session_key = v.export_session_key().unwrap();
    v.lock().unwrap();
    drop(v);

    // Simulate a legacy unseeded store where ver_seq=1's frame is locally absent
    // (partial repair: ver_seq=2 repairs from current chunks, ver_seq=1 cannot yet).
    let store = fs::canonicalize(tmp.path()).unwrap().join(STORE);
    let (saved_rid_1, saved_frame_1): (Vec<u8>, Vec<u8>) = {
        let db = open_encrypted(&store, &mk.local_key(), OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap()
            .unwrap();
        let saved = db
            .query_row(
                "SELECT rid, payload FROM version_frames WHERE seq = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        db.execute_batch(
            "DELETE FROM version_blobs;
             DELETE FROM version_frames WHERE seq = 1;
             UPDATE seen SET payload = NULL WHERE seq = 1;
             DELETE FROM version_index_state;",
        )
        .unwrap();
        saved
    };

    // Unlock offline: unlock repairs only ver_seq=2 and must leave blobs_repaired = 0;
    // offline list_node_versions calls seed_from_local_catalog and must NOT poison blobs_repaired to 1.
    let v = Vault::open(dir.clone(), dir.clone()).unwrap();
    v.unlock_with_session_key(session_key.clone()).unwrap();
    assert_eq!(v.list_node_versions(doc_id).unwrap().len(), 2);
    {
        let g = v.unlocked().unwrap();
        let (blob_rows, repaired_flag): (i64, i32) = g
            .db
            .query_row(
                "SELECT (SELECT count(*) FROM version_blobs),
                        (SELECT blobs_repaired FROM version_index_state WHERE singleton = 1)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (blob_rows, repaired_flag),
            (1, 0),
            "partial repair was poisoned to blobs_repaired = 1"
        );
    }
    v.lock().unwrap();
    drop(v);

    // Once frame 1 is available in version_frames, the next unlock finishes repair and marks 1.
    {
        let db = open_encrypted(&store, &mk.local_key(), OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap()
            .unwrap();
        db.execute(
            "INSERT INTO version_frames(seq, rid, payload) VALUES(1, ?1, ?2)",
            params![saved_rid_1, saved_frame_1],
        )
        .unwrap();
    }
    let v = Vault::open_with_remote(dir.clone(), dir, Box::new(remote)).unwrap();
    v.unlock_with_session_key(session_key).unwrap();
    let g = v.unlocked().unwrap();
    let (blob_rows, repaired_flag): (i64, i32) = g
        .db
        .query_row(
            "SELECT (SELECT count(*) FROM version_blobs),
                    (SELECT blobs_repaired FROM version_index_state WHERE singleton = 1)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((blob_rows, repaired_flag), (2, 1));
}
