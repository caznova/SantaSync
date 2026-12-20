use super::*;
use ssync_format::{FileKey, record::FileInfo};

thread_local! {
    static RESET_CUT: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}
pub(super) fn reset_cut() {
    if let Some(f) = RESET_CUT.take() {
        f();
    }
}

#[test]
fn reset_can_finish_its_sweep_after_lock_but_holds_the_replacement_lane() {
    let l = Library::new();
    let v = &l.vault;
    let db = l.dir.path().join(STORE);
    let blobs = l.dir.path().join("blobs");
    let (cut, before_walk) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        let reset = s.spawn(move || {
            RESET_CUT.set(Some(Box::new(move || {
                cut.send(()).unwrap();
                held.recv().unwrap();
            })));
            v.reset()
        });
        before_walk.recv().unwrap();
        v.lock().unwrap();
        assert!(db.exists() && blobs.exists());
        assert_eq!(v.state(), VaultState::NotConfigured);
        assert!(matches!(
            v.lane.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        release.send(()).unwrap();
        reset.join().unwrap().unwrap();
        assert!(!db.exists() && !blobs.exists());
    });
}

#[test]
fn two_reserved_points_at_full_saturation_release_their_permits() {
    fn hold(v: &Vault, file: &str, count: usize) -> Result<()> {
        let overload = |e| matches!(e, SsyncError::Io(s) if s == "too many concurrent index reads");
        match count {
            0..50 => v.query(|_, _| hold(v, file, count + 1)),
            50..52 => {
                assert!(overload(v.list_pins(0, 1).unwrap_err()));
                v.point_query(|_, _| hold(v, file, count + 1))?;
                assert_eq!(v.open_file(file.into())?.size()?, 2);
                Ok(())
            }
            _ => {
                assert!(overload(v.get_node(ROOT_ID.into()).unwrap_err()));
                assert!(overload(v.read_file(file.into(), 0, 1).unwrap_err()));
                Ok(())
            }
        }
    }
    let lib = Library::new();
    hold(&lib.vault, &lib.files[0], 0).unwrap();
    assert_eq!(
        lib.vault.read_file(lib.files[0].clone(), 0, 1).unwrap(),
        b"o"
    );
}

struct Library {
    dir: tempfile::TempDir,
    vault: Vault,
    key: MasterKey,
    files: [String; 2],
    empty_dir: String,
}
impl Library {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display().to_string();
        let remote = MemoryRemote::new();
        let (header, key, recovery) = VaultHeader::create("pw").unwrap();
        remote.create_vault(&header.to_json().unwrap()).unwrap();
        let vault = Vault::open_with_remote(path.clone(), path, Box::new(remote.clone())).unwrap();
        vault
            .configure("memory".into(), "token".into(), "dev".into())
            .unwrap();
        vault
            .unlock_with_recovery_key(recovery.to_text().to_string())
            .unwrap();
        let ids = [random_id().unwrap(), random_id().unwrap()];
        let empty_dir = random_id().unwrap();
        let mut ops = vec![Op::put(PutNode {
            id: empty_dir.to_vec(),
            parent_id: vec![0; 16],
            kind: 1,
            name: "empty".into(),
            ..Default::default()
        })];
        for (i, id) in ids.iter().enumerate() {
            let fk = FileKey::generate().unwrap();
            let b = ssync_format::seal_chunk(&fk, 0, 2, 65536, b"ok").unwrap();
            let blob = ssync_format::blob_id(&b);
            remote.put_blob(&blob, &b).unwrap();
            ops.push(Op::put(PutNode {
                id: id.to_vec(),
                parent_id: vec![0; 16],
                name: i.to_string(),
                kind: 2,
                file: Some(FileInfo {
                    format_version: 0,
                    key_slots: Vec::new(),
                    chunk_key_slots: Vec::new(),
                    size: 2,
                    chunk_size: 65536,
                    chunk_ids: blob.to_vec(),
                    file_key: fk.as_bytes().to_vec(),
                    content_hash: ssync_format::content_hash(b"ok").to_vec(),
                    media: None,
                    thumb: None,
                 chunk_lengths: Vec::new() }),
                ..Default::default()
            }));
        }
        let rid = random_id().unwrap();
        let record = LogRecord {
            device_id: rid.to_vec(),
            device_counter: 1,
            ops,
            ..Default::default()
        };
        remote
            .append_log(
                &rid,
                &seal_record(&key.log_key(), header.vault_id(), &rid, &record).unwrap(),
                None,
            )
            .unwrap();
        vault.sync_now().unwrap();
        let files = ids.map(hex::encode);
        for id in &files {
            assert_eq!(vault.read_file(id.clone(), 0, 1).unwrap(), b"o");
        }
        Self {
            dir,
            vault,
            key,
            files,
            empty_dir: hex::encode(empty_dir),
        }
    }
}

#[test]
fn reader_cleanup_and_retirement_do_not_depend_on_directory_leases() {
    let l = Library::new();
    let v = &l.vault;
    let reader = v.open_file(l.files[0].clone()).unwrap();
    let mut request = v.unlocked().unwrap().request().unwrap();
    request.scope = RequestScope::FixedReader;
    let parent = tempfile::tempdir().unwrap();
    let moved = parent.path().join("moved");
    fs::rename(l.dir.path(), &moved).unwrap();
    fs::create_dir(l.dir.path()).unwrap();
    assert!(matches!(reader.size(), Err(SsyncError::Io(_))));
    drop(reader);
    let slots = v
        .process_guard()
        .unwrap()
        .session
        .as_ref()
        .unwrap()
        .readers
        .open_count();
    v.lock().unwrap();
    let resumed = v.resume(&request).map(drop);
    assert_eq!((slots, resumed), (0, Err(SsyncError::Locked)));
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn corrupt_local_read_can_close_its_blob_descriptor_after_lock() {
    use std::{sync::mpsc, thread};

    let l = Library::new();
    let v = &l.vault;
    let target = l.files[0].clone();
    let blob: [u8; 32] = v
        .unlocked()
        .unwrap()
        .db
        .query_row(
            "SELECT blob FROM chunks WHERE node=? AND idx=0",
            [hex::decode(&target).unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    let name = hex::encode(blob);
    let path = l.dir.path().join("blobs").join(&name[..2]).join(&name);
    let meta = path.metadata().unwrap();
    let held = || -> std::io::Result<bool> {
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("/usr/sbin/lsof")
                .args([
                    "-nP",
                    "-a",
                    "-p",
                    &std::process::id().to_string(),
                    "-Ff",
                    "--",
                ])
                .arg(&path)
                .output()?;
            match out.status.code() {
                Some(0) => Ok(true),
                Some(1) => Ok(false),
                _ => Err(std::io::Error::other(format!("lsof: {:?}", out.status))),
            }
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(fs::read_dir("/proc/self/fd")?
                .filter_map(|e| e.ok()?.path().metadata().ok())
                .any(|m| (m.dev(), m.ino()) == (meta.dev(), meta.ino())))
        }
    };
    let damaged = vec![0; meta.len() as usize];
    fs::write(&path, &damaged).unwrap();
    let lane = v.lane().unwrap(); // delay the subsequent conditional unlink
    let (ready, opened) = mpsc::channel();
    let observe = v.clone();
    let result = thread::scope(|s| {
        let read = s.spawn(move || {
            AT_LOCAL_READ.set(Some(Box::new(move || {
                // The production path holds the descriptor and a key lease.
                ready.send(()).unwrap();
                while observe.state() == VaultState::Unlocked {
                    thread::yield_now();
                }
            })));
            v.read_file(target, 0, 1)
        });
        opened.recv().unwrap();
        let baseline = held();
        v.lock().unwrap();
        let fd_after_lock = held();
        drop(lane);
        (baseline, fd_after_lock, read.join().unwrap(), held())
    });
    let (baseline, after_lock, read_result, after_drop) = result;
    let (baseline, after_lock, after_drop) =
        (baseline.unwrap(), after_lock.unwrap(), after_drop.unwrap());
    eprintln!(
        "descriptor present: during read={baseline}, after lock={after_lock}, after caller/drop={after_drop}"
    );
    assert!(baseline && !after_drop);
    assert_eq!(read_result, Err(SsyncError::Locked));
    assert_eq!(fs::read(path).unwrap(), damaged);
}

#[test]
fn verified_local_bytes_survive_a_refused_maintenance_checkpoint() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::atomic::{AtomicBool, Ordering};

    let lib = Library::new();
    let reader = lib.vault.open_file(lib.files[0].clone()).unwrap();
    let refused = Arc::new(AtomicBool::new(false));
    let observed = refused.clone();
    {
        let mut g = lib.vault.unlocked().unwrap();
        // Cross the real maintenance threshold, then fault only the optional
        // checkpoint; the local file, keys and index queries are all sound.
        g.db.execute_batch(
            "CREATE TABLE backlog(data); INSERT INTO backlog VALUES(zeroblob(17825792))",
        )
        .unwrap();
        g.db.authorizer(Some(move |ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Pragma {
                pragma_name: "wal_checkpoint",
                ..
            } => {
                observed.store(true, Ordering::SeqCst);
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }))
        .unwrap();
    }
    let got = reader.read(0, 1);
    assert!(refused.load(Ordering::SeqCst));
    assert_eq!(got, Ok(b"o".to_vec()));
}

#[test]
fn one_cached_byte_after_a_released_snapshot_measures_backfill() {
    let lib = Library::new();
    let v = &lib.vault;
    let reader = v.open_file(lib.files[0].clone()).unwrap();
    let main = lib.dir.path().join(STORE);
    let wal = side_path(&main, "-wal");
    // Model the newly allocated pages of an import behind a real old read mark.
    // Touch no user tables and release the mark before asking for one local byte.
    v.query(|db, _| {
        db.query_row("SELECT cursor FROM config", [], |_| Ok(()))?;
        let g = v.unlocked()?;
        g.db.execute_batch(
            "CREATE TABLE backlog(data); INSERT INTO backlog VALUES(zeroblob(41943040))",
        )?;
        Ok(())
    })
    .unwrap();
    let before = main.metadata().unwrap().len();
    let pending = wal.metadata().unwrap().len();
    assert!(pending > 32 << 20);
    assert_eq!(reader.read(0, 1).unwrap(), b"o");
    let after = main.metadata().unwrap().len();
    eprintln!("one-byte local read: WAL {pending}, main {before} -> {after}");
    // A local read must not pay for vault-sized work. This is a lower bound
    // from file growth, not an elapsed-time assertion or a disk-cache estimate.
    assert!(after - before < 32 << 20, "read backfilled the import WAL");
}

#[test]
fn rowless_read_permit_does_not_pin_the_playback_wal() {
    let lib = Library::new();
    let v = &lib.vault;
    let wal = lib.dir.path().join("store.db-wal");
    let size = || wal.metadata().unwrap().len();
    let playback = v.open_file(lib.files[0].clone()).unwrap();
    let hit = || assert_eq!(playback.read(0, 1).unwrap(), b"o");
    v.query(|db, _| {
        db.query_row("SELECT cursor FROM config", [], |_| Ok(()))?;
        for _ in 0..1500 {
            hit();
            if size() > 32 << 20 {
                break;
            }
        }
        Ok(())
    })
    .unwrap();
    let before = size();
    assert!(before > 32 << 20);
    // Original read mark is gone. This query is descheduled immediately after
    // deferred BEGIN, before the first btree read, not holding that snapshot.
    v.query(|_, _| {
        for _ in 0..1200 {
            hit();
        }
        Ok(())
    })
    .unwrap();
    let after = size();
    assert!(
        after <= before + (16 << 20),
        "without a SQLite snapshot: WAL grew {before} -> {after}"
    );
}

#[test]
fn same_key_replacement_store_does_not_inherit_an_old_receipt() {
    use std::os::unix::fs::MetadataExt;
    let lib = Library::new();
    let data = fs::canonicalize(lib.dir.path()).unwrap();
    let store = data.join(STORE);
    let inode = store.metadata().unwrap().ino();
    let lane = lib.vault.lane().unwrap();
    assert_eq!(
        lib.vault.read_file(lib.files[0].clone(), 0, 1).unwrap(),
        b"o"
    );
    drop(lane);
    lib.vault.lock().unwrap();
    // A restore can write another valid store of this vault into the same
    // inode. The key and file identity alone don't identify the logical clock.
    let other = tempfile::tempdir().unwrap();
    let path = other.path().display().to_string();
    let remote = MemoryRemote::new();
    remote
        .create_vault(&fs::read(data.join(HEADER)).unwrap())
        .unwrap();
    let replacement = Vault::open_with_remote(path.clone(), path, Box::new(remote)).unwrap();
    replacement
        .configure("memory".into(), "token".into(), "other".into())
        .unwrap();
    replacement.unlock_with_password("pw".into()).unwrap();
    replacement.lock().unwrap();
    let bytes = fs::read(other.path().join(STORE)).unwrap();
    fs::write(&store, bytes).unwrap();
    assert_eq!(store.metadata().unwrap().ino(), inode);
    let (_, staged) = uses::Journal::open(&store, lib.key.local_key()).unwrap();
    assert_eq!(staged, 0, "replacement inherited old store's use stamp");
    lib.vault.reset().unwrap();
    assert!(
        !fs::read_dir(data).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(uses::PREFIX)),
        "reset retained old use receipts"
    );
}

#[test]
fn inventory_removes_a_damaged_live_inode_without_crediting_its_space() {
    let lib = Library::new();
    let v = &lib.vault;
    let node = hex::decode(&lib.files[0]).unwrap();
    let blob: Vec<u8> = v
        .unlocked()
        .unwrap()
        .db
        .query_row("SELECT blob FROM chunks WHERE node=?", [node], |r| r.get(0))
        .unwrap();
    let hex = hex::encode(blob);
    let path = lib.dir.path().join("blobs").join(&hex[..2]).join(&hex);
    let part = lib.dir.path().join("restore");
    fs::write(&part, [0; 17]).unwrap();
    fs::rename(part, &path).unwrap();
    let evictor = v.clone();
    AT_LOCAL_READ.set(Some(Box::new(move || {
        // Only the other, complete 43-byte blob was actually freed.
        assert_eq!(evictor.clear_cache().unwrap(), 43);
        assert!(!path.exists());
    })));
    assert!(matches!(
        v.read_file(lib.files[0].clone(), 0, 1),
        Err(SsyncError::Corrupt(_))
    ));
}

#[test]
fn orphan_use_receipt_is_applied_at_read_time_even_if_drained_after_lock() {
    let lib = Library::new();
    let v = &lib.vault;
    // File A is present without its local row, as after a restore. Force
    // both subsequent hits through the durable writer handoff.
    v.unlocked()
        .unwrap()
        .db
        .execute(
            "DELETE FROM local WHERE blob=(SELECT blob FROM chunks WHERE node=?)",
            [hex::decode(&lib.files[0]).unwrap()],
        )
        .unwrap();
    let lane = v.lane().unwrap();
    for name in &lib.files {
        assert_eq!(v.read_file(name.clone(), 0, 1).unwrap(), b"o");
    }
    let expected = v
        .unlocked()
        .unwrap()
        .clock
        .load(std::sync::atomic::Ordering::Relaxed)
        - 1;
    v.lock().unwrap();
    drop(lane);
    v.unlock_with_session_key(lib.key.as_bytes().to_vec())
        .unwrap();
    let actual: i64 = v
        .unlocked()
        .unwrap()
        .db
        .query_row(
            "SELECT used FROM local JOIN chunks USING(blob) WHERE node=?",
            [hex::decode(&lib.files[0]).unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn recovery_removes_a_fully_acknowledged_use_journal() {
    let lib = Library::new();
    let v = &lib.vault;
    let store = fs::canonicalize(lib.dir.path()).unwrap().join(STORE);
    let journal = store.with_file_name(uses::name(&store).unwrap().unwrap());
    let lane = v.lane().unwrap();
    assert_eq!(v.read_file(lib.files[0].clone(), 0, 1).unwrap(), b"o");
    drop(lane);
    v.lock().unwrap();
    // Crash boundary: acknowledgement COMMIT reached disk, unlink didn't.
    let db = open_encrypted(
        &journal,
        &lib.key.local_key(),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .unwrap()
    .unwrap();
    assert_eq!(db.execute("DELETE FROM pending", []).unwrap(), 1);
    drop(db);
    v.unlock_with_session_key(lib.key.as_bytes().to_vec())
        .unwrap();
    assert!(
        !journal.exists(),
        "left a finished handoff in the store directory"
    );
}

#[test]
fn later_hit_cannot_hide_a_receipt_already_due_for_eviction_ordering() {
    let lib = Library::new();
    let v = &lib.vault;
    let mut g = v.unlocked().unwrap();
    let (a, old): (ssync_format::Hash, i64) =
        g.db.query_row(
            "SELECT blob,used FROM local ORDER BY used LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let uses = g.uses.clone();
    let due = old + 100;
    uses.record(&a, due).unwrap();
    // Writer has chosen its finite cutoff. A second completed hit coalesces
    // while it is detached but before it starts reading receipts.
    uses.record(&a, due + 1).unwrap();
    uses.drain(v, &mut g, &false.into(), due, false).unwrap();
    let applied: i64 =
        g.db.query_row("SELECT used FROM local WHERE blob=?", [a], |r| r.get(0))
            .unwrap();
    assert!(
        applied >= due,
        "receipt {due} hidden by subsequent hit; applied {applied}"
    );
}

#[test]
fn deferred_uses_survive_closing_and_reopening_the_store() {
    let lib = Library::new();
    let [a, b] = lib.files;
    let lane = lib.vault.lane().unwrap();
    for id in [&a, &b, &a] {
        assert_eq!(lib.vault.read_file(id.clone(), 0, 1).unwrap(), b"o");
    }
    lib.vault.lock().unwrap();
    drop(lane);
    drop(lib.vault);
    let path = lib.dir.path().display().to_string();
    let reopened =
        Vault::open_with_remote(path.clone(), path, Box::new(MemoryRemote::new())).unwrap();
    reopened
        .unlock_with_session_key(lib.key.as_bytes().to_vec())
        .unwrap();
    assert_eq!(reopened.evict_cache(1).unwrap(), 43);
    assert_eq!(reopened.get_node(a).unwrap().local, LocalState::Full);
    assert_eq!(reopened.get_node(b).unwrap().local, LocalState::None);
}

#[test]
fn contended_hit_survives_process_exit_without_lock_or_destructors() {
    const CHILD: &str = "SSYNC_TEST_STAGED_USE_DIR";
    let open = |path: String| {
        Vault::open_with_remote(path.clone(), path, Box::new(MemoryRemote::new())).unwrap()
    };
    if let Ok(path) = std::env::var(CHILD) {
        let vault = open(path);
        vault.unlock_with_password("pw".into()).unwrap();
        let _writer = vault.lane().unwrap();
        assert_eq!(
            vault
                .read_file(std::env::var("SSYNC_TEST_STAGED_USE_ID").unwrap(), 0, 1)
                .unwrap(),
            b"o"
        );
        std::process::exit(88);
    }
    let lib = Library::new();
    let [a, b] = lib.files;
    let path = lib.dir.path().display().to_string();
    lib.vault.lock().unwrap();
    drop(lib.vault);
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::review17::contended_hit_survives_process_exit_without_lock_or_destructors",
            "--exact",
        ])
        .env(CHILD, &path)
        .env("SSYNC_TEST_STAGED_USE_ID", &a)
        .status()
        .unwrap();
    assert_eq!(child.code(), Some(88));
    let vault = open(path);
    vault
        .unlock_with_session_key(lib.key.as_bytes().to_vec())
        .unwrap();
    assert_eq!(vault.evict_cache(1).unwrap(), 43);
    assert_eq!(vault.get_node(a).unwrap().local, LocalState::Full);
    assert_eq!(vault.get_node(b).unwrap().local, LocalState::None);
}

#[test]
fn completed_hit_remains_recent_when_lock_cancels_an_unrelated_mutation() {
    use std::{sync::mpsc, thread};
    let lib = Library::new();
    let v = &lib.vault;
    let [a, b] = &lib.files;
    // B is newer up to this point. Pause the unrelated writer in its WAL
    // hook, after commit but before it can drain cache-hit credits.
    let (ready, at_commit) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let mut cut = Some((ready, held));
    v.unlocked()
        .unwrap()
        .db
        .wal_hook(Some(move |_: &mut rusqlite::hooks::Wal, _: i32| {
            if let Some((ready, held)) = cut.take() {
                ready.send(()).unwrap();
                held.recv().unwrap();
            }
            Ok(())
        }))
        .unwrap();
    thread::scope(|s| {
        let mutation = s.spawn(|| v.set_pinned(lib.empty_dir.clone(), true));
        at_commit.recv().unwrap();
        assert_eq!(v.read_file(a.clone(), 0, 1).unwrap(), b"o");
        let (joined, fence) = mpsc::channel();
        let lock = s.spawn(move || {
            JOIN_WRITER.set(Some(joined));
            v.lock()
        });
        fence.recv().unwrap();
        release.send(()).unwrap();
        lock.join().unwrap().unwrap();
        assert_eq!(mutation.join().unwrap(), Err(SsyncError::Locked));
    });
    v.unlock_with_session_key(lib.key.as_bytes().to_vec())
        .unwrap();
    assert_eq!(v.evict_cache(1).unwrap(), 43);
    assert_eq!(
        (
            v.get_node(a.clone()).unwrap().local,
            v.get_node(b.clone()).unwrap().local
        ),
        (LocalState::Full, LocalState::None),
        "evicted the last completed hit"
    );
}
