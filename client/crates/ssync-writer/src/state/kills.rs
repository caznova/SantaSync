//! Kill the real importer with an actual SQL statement in flight. The SQL function and TEMP
//! trigger exist only on this child test connection; release builds have no crash switches.
use super::*;
use crate::{ImportOptions, Writer, progress::measured, source::Source};
use ssync_format::{LogRecord, VaultHeader, open_record, record::op};
use ssync_net::{HttpRemote, MemoryRemote, Remote};
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
};

const EVENT: &str = "writer transaction at cut";

pub(super) fn creation_cut() {
    if env::var_os("SSYNC_TEST_CREATION_CUT").is_some() {
        println!("{EVENT}");
        std::io::stdout().flush().unwrap();
        loop {
            std::thread::park();
        }
    }
}

#[test]
fn kill_during_first_creation() {
    let key = ssync_format::LocalKey::from_bytes(&[3; 32]);
    if env::var_os("SSYNC_TEST_CREATION_CUT").is_some() {
        State::open(Path::new("."), [1; 16], &key).unwrap();
        panic!("missed creation cut");
    }
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "state::kills::kill_during_first_creation",
            "--nocapture",
        ])
        .current_dir(dir.path())
        .env("SSYNC_TEST_CREATION_CUT", "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let reached = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(std::result::Result::ok)
        .any(|s| s.contains(EVENT));
    assert!(reached);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!dir.path().join("writer.db").exists());
    let device = State::open(dir.path(), [1; 16], &key).unwrap().device;
    assert_eq!(
        State::open(dir.path(), [1; 16], &key).unwrap().device,
        device
    );
    assert!(!dir.path().join(".ssync-writer-creating").exists());
}

#[test]
fn kill_every_group_commit_boundary() {
    if let Ok(trigger) = env::var("SSYNC_TEST_SQL_CUT") {
        let remote = HttpRemote::new(&env::var("SSYNC_TEST_URL").unwrap(), TEST_TOKEN).unwrap();
        let writer = Writer::join(&remote, "test").unwrap();
        let source = Source::new(Path::new("src")).unwrap();
        let state = State::open(Path::new("state"), writer.vault, &writer.local_key).unwrap();
        state
            .db
            .create_scalar_function(
                "stop_here",
                0,
                rusqlite::functions::FunctionFlags::default(),
                |_| -> rusqlite::Result<i32> {
                    println!("{EVENT}");
                    std::io::stdout().flush().unwrap();
                    loop {
                        std::thread::park();
                    }
                },
            )
            .unwrap();
        state
            .db
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER cut {trigger} BEGIN SELECT stop_here(); END"
            ))
            .unwrap();
        measured(&|_| {}, |m| {
            writer.import_into(source, state, &ImportOptions::default(), &[], m)
        })
        .unwrap();
        panic!("did not hit transaction cut");
    }

    let (header, master, _) = VaultHeader::create("test").unwrap();
    for (trigger, posted) in [
        ("AFTER INSERT ON sources", false),
        ("AFTER INSERT ON staging", false),
        ("AFTER INSERT ON chunks", false),
        ("AFTER INSERT ON pending", false),
        (
            "AFTER UPDATE OF undo_required ON installation WHEN new.undo_required=2 AND new.outstanding IS NOT NULL",
            false,
        ),
        (
            "AFTER UPDATE OF undo_required ON installation WHEN new.undo_required=0 AND old.outstanding IS NOT NULL",
            true,
        ),
        (
            "AFTER INSERT ON receipts WHEN (SELECT count(*) FROM receipts)=2",
            false,
        ),
        (
            "AFTER INSERT ON imported WHEN (SELECT count(*) FROM imported)=2",
            true,
        ),
        ("AFTER DELETE ON staging", true),
        ("AFTER DELETE ON pending", true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        let dir = root.path().join("state");
        fs::create_dir(&src).unwrap();
        for name in ["a", "b", "c"] {
            fs::write(src.join(name), name).unwrap();
        }
        let store = MemoryRemote::new();
        store.create_vault(&header.to_json().unwrap()).unwrap();
        let peer = TestServer::with_store(TEST_TOKEN, store.clone()).unwrap();
        let mut child = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "state::kills::kill_every_group_commit_boundary",
                "--nocapture",
            ])
            .current_dir(root.path())
            .env("SSYNC_TEST_URL", peer.url())
            .env("SSYNC_TEST_SQL_CUT", trigger)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let reached = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .map_while(std::result::Result::ok)
            .any(|s| s.contains(EVENT));
        assert!(
            reached,
            "{trigger}: child exited before cut: {}",
            child.wait().unwrap()
        );
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        assert_eq!(store.log_head().unwrap(), u64::from(posted), "{trigger}");
        let state = State::open(&dir, *header.vault_id(), &master.local_key()).unwrap();
        assert_eq!(
            state
                .db
                .query_row("SELECT count(*) FROM imported", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0,
            "{trigger}"
        );
        drop(state);
        let writer = Writer::join_with_master_key(&store, &master, header.vault_id()).unwrap();
        let run = || {
            writer
                .import(&src, &dir, &ImportOptions::default(), |_| {})
                .unwrap()
        };
        assert!(run().is_success());
        assert_eq!(run().unchanged_files, 3);
        assert_eq!(store.log_head().unwrap(), 1, "{trigger}");
        let entry = store
            .read_log(0, 1, 1 << 20)
            .unwrap()
            .entries
            .pop()
            .unwrap();
        let record: LogRecord = open_record(
            &master.log_key(),
            header.vault_id(),
            &entry.record_id,
            &entry.payload,
        )
        .unwrap();
        let mut names = vec![];
        for o in record.ops {
            let Some(op::Kind::Put(p)) = o.kind else {
                panic!("not a put")
            };
            let f = p.file.unwrap();
            assert_eq!(f.format_version, 2, "fresh stage must survive as v2");
            let bytes = store.get_blob(&f.chunk_id(0).unwrap()).unwrap();
            let plain =
                ssync_format::blob::open_file_chunk(&f, header.vault_id(), 0, &bytes).unwrap();
            assert_eq!(&plain[..], p.name.as_bytes());
            names.push(p.name.clone());
        }
        names.sort();
        assert_eq!(names, ["a", "b", "c"], "{trigger}");
    }
}

#[test]
fn interrupted_scan_keeps_failed_directory_witness() {
    const CHILD: &str = "SSYNC_TEST_SCAN_CUT";
    const CUT: i32 = 93;
    if let Ok(url) = env::var(CHILD) {
        let remote = HttpRemote::new(&url, TEST_TOKEN).unwrap();
        let w = Writer::join(&remote, "test").unwrap();
        let source = Source::new(Path::new("src")).unwrap();
        let state = State::open(Path::new("state"), w.vault, &w.local_key).unwrap();
        // After root readdir has seen z, hide it. The stack visits z before a.
        state
            .db
            .create_scalar_function("hide", 0, Default::default(), |_| {
                fs::rename("src/z", "parked").unwrap();
                Ok(0i32)
            })
            .unwrap();
        state
            .db
            .create_scalar_function("cut", 0, Default::default(), |_| -> rusqlite::Result<i32> {
                std::process::exit(CUT);
            })
            .unwrap();
        state.db.execute_batch("CREATE TEMP TRIGGER hide AFTER UPDATE OF size ON sources WHEN CAST(new.path AS TEXT) LIKE '%/swap' BEGIN SELECT hide(); END;
            CREATE TEMP TRIGGER cut AFTER UPDATE OF size ON sources WHEN CAST(new.path AS TEXT) LIKE '%/a/cut' BEGIN SELECT cut(); END;").unwrap();
        measured(&|_| {}, |m| {
            w.import_into(source, state, &ImportOptions::default(), &[], m)
        })
        .unwrap();
        panic!("missed scan cut");
    }
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("src");
    let dir = root.path().join("state");
    for d in ["a", "z"] {
        fs::create_dir_all(src.join(d)).unwrap();
    }
    for file in ["swap", "z/photo", "a/cut", "keep"] {
        fs::write(src.join(file), b"old").unwrap();
    }
    let store = MemoryRemote::new();
    let peer = TestServer::with_store(TEST_TOKEN, store.clone()).unwrap();
    let (w, _) = Writer::create(&store, "test").unwrap();
    let run = || {
        w.import(&src, &dir, &ImportOptions::default(), |_| {})
            .unwrap()
    };
    assert_eq!(run().imported_files, 4);
    for file in ["swap", "a/cut"] {
        fs::write(src.join(file), b"longer").unwrap();
    }
    let head = store.log_head().unwrap();
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "state::kills::interrupted_scan_keeps_failed_directory_witness",
        ])
        .env(CHILD, peer.url())
        .current_dir(root.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(CUT));
    assert_eq!(store.log_head().unwrap(), head);
    fs::rename(root.path().join("parked"), src.join("z")).unwrap();
    let report = run();
    assert!(report.is_success(), "{report:?}");
    assert_eq!((report.imported_files, report.unchanged_files), (3, 1));
    assert_eq!(run().unchanged_files, 4);
}

#[test]
fn generated_preview_survives_interrupt_before_candidate_commit() {
    const CHILD: &str = "SSYNC_TEST_THUMBNAIL_COMMIT_CUT";
    const CUT: i32 = 92;
    if let Ok(url) = env::var(CHILD) {
        let remote = HttpRemote::new(&url, TEST_TOKEN).unwrap();
        let w = Writer::join(&remote, "test").unwrap();
        let source = Source::new(Path::new("src")).unwrap();
        let state = State::open(Path::new("state"), w.vault, &w.local_key).unwrap();
        state
            .db
            .create_scalar_function(
                "cut",
                0,
                rusqlite::functions::FunctionFlags::default(),
                |_| -> rusqlite::Result<i32> {
                    std::process::exit(CUT);
                },
            )
            .unwrap();
        state
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER cut AFTER INSERT ON staged_thumbs BEGIN SELECT cut(); END",
            )
            .unwrap();
        measured(&|_| {}, |m| {
            w.import_into(source, state, &ImportOptions::default(), &[], m)
        })
        .unwrap();
        panic!("missed preview cut");
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    fs::create_dir(&src).unwrap();
    image::RgbImage::new(40, 60)
        .save(src.join("photo.png"))
        .unwrap();
    let store = MemoryRemote::new();
    let peer = TestServer::with_store(TEST_TOKEN, store.clone()).unwrap();
    let (w, _) = Writer::create(&store, "test").unwrap();
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "state::kills::generated_preview_survives_interrupt_before_candidate_commit",
        ])
        .env(CHILD, peer.url())
        .current_dir(dir.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(CUT));
    assert_eq!(store.log_head().unwrap(), 0);
    let opts = ImportOptions {
        thumbnails: false,
        ..Default::default()
    };
    let r = w
        .import(&src, &dir.path().join("state"), &opts, |_| {})
        .unwrap();
    assert!(r.is_success());
    let entry = store
        .read_log(0, 1, 8 << 20)
        .unwrap()
        .entries
        .pop()
        .unwrap();
    let record = open_record(&w.log_key, &w.vault, &entry.record_id, &entry.payload).unwrap();
    let Some(op::Kind::Put(p)) = record.ops[0].kind.as_ref() else {
        panic!("not a put")
    };
    assert!(
        p.file.as_ref().unwrap().thumb.is_some(),
        "restart committed photo.png without its already generated thumbnail"
    );
}

/// Stop rollback when its WAL hits a real per-file limit. Only the child process is limited.
#[test]
fn falling_head_rollback_survives_an_interrupted_snapshot_restore() {
    const CHILD: &str = "SSYNC_TEST_LIMIT_ROLLBACK";
    if env::var_os(CHILD).is_some() {
        let (h, mk, _) = VaultHeader::create("test").unwrap();
        fs::write("header", h.to_json().unwrap()).unwrap();
        let remote = MemoryRemote::new();
        remote.create_vault(&h.to_json().unwrap()).unwrap();
        let w = Writer::join_with_master_key(&remote, &mk, h.vault_id()).unwrap();
        let src = Path::new("source");
        let dir = Path::new("state");
        fs::create_dir(src).unwrap();
        fs::write(src.join("old"), "old").unwrap();
        w.import(src, dir, &ImportOptions::default(), |_| {})
            .unwrap();
        let state = State::open(dir, w.vault, &w.local_key).unwrap();
        state.db.execute_batch("INSERT INTO sources(vault,path) VALUES (zeroblob(16),zeroblob(4000000)); PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        drop(state);
        fs::create_dir(src.join("new")).unwrap();
        fs::write(src.join("new/photo"), "new").unwrap();
        let cut = std::sync::Once::new();
        let result = w.import(src, dir, &ImportOptions::default(), |p| {
            if p.files_done == 2 {
                cut.call_once(|| {
                    let wal = fs::metadata(dir.join("writer.db-wal")).unwrap().len();
                    assert!(wal < 512 * 1024);
                    use rustix::process::{Resource, getrlimit, setrlimit};
                    let mut limit = getrlimit(Resource::Fsize);
                    limit.current = Some(1 << 20); // small append fits; rollback of the whole DB does not
                    setrlimit(Resource::Fsize, limit).unwrap();
                    remote.fail_after(0, 1, ssync_net::RemoteError::HeadMismatch { head: 0 });
                    fs::write("reached-cut", []).unwrap();
                });
            }
        });
        // On systems returning EFBIG rather than terminating the child the rollback also fails.
        assert!(result.is_err(), "{result:?}");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "state::kills::falling_head_rollback_survives_an_interrupted_snapshot_restore",
            "--nocapture",
        ])
        .current_dir(root.path())
        .env(CHILD, "1")
        .status()
        .unwrap();
    assert!(
        root.path().join("reached-cut").exists(),
        "child exited before injection: {status}"
    );
    let h = VaultHeader::from_json(&fs::read(root.path().join("header")).unwrap()).unwrap();
    let mk = h.open_with_password("test").unwrap();
    let state = State::open(&root.path().join("state"), *h.vault_id(), &mk.local_key()).unwrap();
    let count = |table| {
        state
            .db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| {
                r.get::<_, usize>(0)
            })
            .unwrap()
    };
    assert_eq!(
        (count("folders"), count("imported"), count("pending")),
        (0, 1, 0),
        "next open lost the rollback after child status {status}"
    );
}

/// The undo decision has been made, but the transaction that marks writer.db has
/// not committed. A killed SQLite writer rolls that transaction back on reopen.
#[test]
fn interrupted_undo_marker_cannot_discard_authoritative_snapshot() {
    const CHILD: &str = "SSYNC_TEST_CUT_MARKING_UNDO";
    let key = LocalKey::from_bytes(&[9; 32]);
    let vault = [1; 16];
    if env::var_os(CHILD).is_some() {
        let mut state = State::open(Path::new("."), vault, &key).unwrap();
        let snapshot = state.snapshot(&key).unwrap();
        state
            .db
            .execute(
                "INSERT INTO sources(vault,path) VALUES(?,?)",
                params![vault, b"new/photo"],
            )
            .unwrap();
        state
            .db
            .create_scalar_function(
                "exit_at_marker",
                0,
                rusqlite::functions::FunctionFlags::default(),
                |_| -> rusqlite::Result<i32> { std::process::exit(73) },
            )
            .unwrap();
        state.db.execute_batch("CREATE TEMP TRIGGER cut AFTER UPDATE OF undo_required ON installation WHEN new.undo_required=1 BEGIN SELECT exit_at_marker(); END").unwrap();
        state.restore_snapshot(&snapshot, &key).unwrap();
        panic!("missed uncommitted marker cut");
    }
    let root = tempfile::tempdir().unwrap();
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "state::kills::interrupted_undo_marker_cannot_discard_authoritative_snapshot",
        ])
        .env(CHILD, "1")
        .current_dir(root.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    assert!(root.path().join(SNAPSHOT_NAME).is_file());
    let state = State::open(root.path(), vault, &key).unwrap();
    let paths: u64 = state
        .db
        .query_row("SELECT count(*) FROM sources", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        paths,
        0,
        "retained new/photo; snapshot still exists: {}",
        root.path().join(SNAPSHOT_NAME).exists()
    );
}

pub(super) fn undo_cut(step: &str) {
    if env::var("SSYNC_TEST_UNDO_CUT").as_deref() == Ok(step) {
        println!("{EVENT}");
        std::io::stdout().flush().unwrap();
        loop {
            std::thread::park();
        }
    }
}

#[test]
fn repeated_kills_before_and_after_the_undo_commit() {
    let key = LocalKey::from_bytes(&[9; 32]);
    if env::var_os("SSYNC_TEST_UNDO_CUT").is_some() {
        let mut state = State::open(Path::new("."), [1; 16], &key).unwrap();
        if env::var_os("SSYNC_TEST_START_UNDO").is_some() {
            let snapshot = state.snapshot(&key).unwrap();
            state
                .db
                .execute("UPDATE installation SET counter=?", [9u64.to_be_bytes()])
                .unwrap();
            state.restore_snapshot(&snapshot, &key).unwrap();
        }
        panic!("missed undo cut");
    }
    let root = tempfile::tempdir().unwrap();
    for (start, cut) in [
        (true, "before copy"),
        (false, "before copy"),
        (false, "after commit"),
    ] {
        let mut cmd = Command::new(env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "state::kills::repeated_kills_before_and_after_the_undo_commit",
            "--nocapture",
        ])
        .current_dir(root.path())
        .env("SSYNC_TEST_UNDO_CUT", cut)
        .stdout(Stdio::piped());
        if start {
            cmd.env("SSYNC_TEST_START_UNDO", "1");
        }
        let mut child = cmd.spawn().unwrap();
        let reached = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .map_while(std::result::Result::ok)
            .any(|s| s.contains(EVENT));
        assert!(reached, "missed {cut}: {}", child.wait().unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(root.path().join(SNAPSHOT_NAME).is_file());
    }
    let state = State::open(root.path(), [1; 16], &key).unwrap();
    assert_eq!(state.confirmed_counter().unwrap(), 0);
    assert!(!root.path().join(SNAPSHOT_NAME).exists());
}

/// Cross the real POST, lose the retreat answer before recording it, and repeatedly
/// kill recovery of that ambiguous proposal. No run receipt survives any of the cuts.
#[test]
fn kills_across_retreat_and_uncertain_proposal_recovery() {
    const RUN: &str = "SSYNC_TEST_RETREAT_RUN";
    let dir = Path::new("state");
    if env::var_os(RUN).is_some() {
        let remote = MemoryRemote::new();
        let (writer, _) = Writer::create(&remote, "test").unwrap();
        fs::write("vault-header", remote.get_vault().unwrap().unwrap().bytes).unwrap();
        fs::create_dir_all("source/folder").unwrap();
        fs::write("source/folder/file", b"new").unwrap();
        let cut = std::sync::Once::new();
        let _ = writer.import(Path::new("source"), dir, &ImportOptions::default(), |p| {
            if p.files_done == 1 {
                cut.call_once(|| {
                    remote.fail_after(0, 1, ssync_net::RemoteError::HeadMismatch { head: 0 })
                });
            }
        });
        panic!("missed retreat cut");
    }
    let reopen = |root: &Path| {
        let h = VaultHeader::from_json(&fs::read(root.join("vault-header")).unwrap()).unwrap();
        let key = h.open_with_password("test").unwrap().local_key();
        State::open(&root.join(dir), *h.vault_id(), &key).unwrap()
    };
    if env::var_os("SSYNC_TEST_UNDO_CUT").is_some() {
        reopen(Path::new("."));
        panic!("missed reopen cut");
    }
    let root = tempfile::tempdir().unwrap();
    for (i, point) in [
        "retreat reply",
        "preserving proposals",
        "proposals committed",
        "before copy",
        "after commit",
    ]
    .iter()
    .enumerate()
    {
        let mut cmd = Command::new(env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "state::kills::kills_across_retreat_and_uncertain_proposal_recovery",
            "--nocapture",
        ])
        .current_dir(root.path())
        .env("SSYNC_TEST_UNDO_CUT", point)
        .stdout(Stdio::piped());
        if i == 0 {
            cmd.env(RUN, "1");
        }
        let mut child = cmd.spawn().unwrap();
        let reached = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .map_while(std::result::Result::ok)
            .any(|l| l.contains(EVENT));
        assert!(reached, "missed {point}: {}", child.wait().unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(root.path().join(dir).join(SNAPSHOT_NAME).exists());
    }
    let state = reopen(root.path());
    for table in ["folders", "imported", "routes"] {
        assert_eq!(
            state
                .db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    assert_eq!(state.confirmed_counter().unwrap(), 0);
    assert_eq!(state.pending_ids().unwrap().len(), 2); // watches only, never receipts
    assert!(!root.path().join(dir).join(SNAPSHOT_NAME).exists());
}

/// Contrast a kill while creating scratch with a kill while restoring authoritative state.
#[test]
fn interrupted_initial_snapshot_is_disposable_under_the_directory_lock() {
    const CHILD: &str = "SSYNC_TEST_LIMIT_SCRATCH";
    let key = LocalKey::from_bytes(&[7; 32]);
    if env::var_os(CHILD).is_some() {
        let state = State::open(Path::new("."), [1; 16], &key).unwrap();
        use rustix::process::{Resource, getrlimit, setrlimit};
        let mut limit = getrlimit(Resource::Fsize);
        limit.current = Some(1 << 20);
        setrlimit(Resource::Fsize, limit).unwrap();
        assert!(state.snapshot(&key).is_err());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path(), [1; 16], &key).unwrap();
    state
        .db
        .execute(
            "INSERT INTO sources(vault,path) VALUES(zeroblob(16),zeroblob(4000000))",
            [],
        )
        .unwrap();
    let copy = state.snapshot(&key).unwrap();
    let scratch = dir.path().join(SNAPSHOT_NAME);
    let bytes = fs::metadata(&scratch).unwrap().len();
    assert!(bytes > 1 << 20);
    assert!(matches!(
        State::open(dir.path(), [1; 16], &key),
        Err(Error::State(_))
    ));
    assert_eq!(fs::metadata(&scratch).unwrap().len(), bytes);
    drop(copy);
    let device = state.device;
    drop(state);
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "state::kills::interrupted_initial_snapshot_is_disposable_under_the_directory_lock",
            "--nocapture",
        ])
        .current_dir(dir.path())
        .env(CHILD, "1")
        .status()
        .unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert!(
        status.success() || status.signal() == Some(rustix::process::Signal::XFSZ.as_raw()),
        "{status}"
    );
    eprintln!(
        "backup interruption: {status}; leftover scratch length {:?}",
        fs::metadata(&scratch).ok().map(|m| m.len())
    );
    let state = State::open(dir.path(), [1; 16], &key).unwrap();
    assert_eq!(state.device, device);
    assert_eq!(
        state
            .db
            .query_row("SELECT length(path) FROM sources", [], |r| r
                .get::<_, usize>(0))
            .unwrap(),
        4_000_000
    );
    assert!(!scratch.exists());
}

/// Scale down the path-byte bound and SQLite heap together. The hard limit is
/// process-wide, so each mode gets its own child, away from parallel cargo tests.
#[test]
fn repair_confirmation_streams_deep_paths_like_an_ordinary_confirmation() {
    const CHILD: &str = "SSYNC_TEST_REPAIR_HEAP_MODE";
    let Ok(mode) = env::var(CHILD) else {
        for mode in ["ordinary", "repair"] {
            let dir = tempfile::tempdir().unwrap();
            let status = Command::new(env::current_exe().unwrap())
                .args(["--exact", "state::kills::repair_confirmation_streams_deep_paths_like_an_ordinary_confirmation", "--nocapture"])
                .env(CHILD, mode).current_dir(dir.path()).status().unwrap();
            assert!(
                status.success(),
                "{mode} confirmation did not fit: {status}"
            );
        }
        return;
    };
    let limit = confirm_deep_batch(&mode, 400, 256, 12 << 20);
    assert_eq!(limit, 12 << 20);
}

#[test]
#[ignore = "full review shape: several GiB of SQLCipher data"]
fn full_size_repair_confirmation() {
    assert_eq!(confirm_deep_batch("repair", 5000, 1000, 64 << 20), 64 << 20);
}

fn confirm_deep_batch(mode: &str, depth: usize, rows: i64, heap_bytes: i64) -> i64 {
    let vault = [1; 16];
    let record = [2; 16];
    let parent = [3u8; 16];
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::open(dir.path(), vault, &LocalKey::from_bytes(&[4; 32])).unwrap();
    let prefix = format!("/{}/", vec!["a".repeat(255); depth].join("/"));
    let tx = state.db.transaction().unwrap();
    tx.execute(
        "INSERT INTO proposals(id,vault,head,repair) VALUES(?,?,zeroblob(8),?)",
        params![record, vault, mode == "repair"],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO pending(vault,id,head,sealed,repair) VALUES(?,?,zeroblob(8),x'01',?)",
        params![vault, record, mode == "repair"],
    )
    .unwrap();
    let mut decisions = Vec::new();
    for i in 1..=rows {
        let path = format!("{prefix}file{i}");
        let node = (i as u128).to_be_bytes();
        tx.execute(
            "INSERT INTO sources(id,vault,path) VALUES(?,?,?)",
            params![i, vault, path.as_bytes()],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO receipts VALUES(?,?,1,'0',?,zeroblob(32),x'2f',?,zeroblob(?),x'2f',zeroblob(32),?,0)",
            params![
                record,
                i,
                node,
                path.trim_start_matches('/').as_bytes(),
                (depth + 1) * 16,parent
            ],
        )
        .unwrap();
        decisions.push((i, node, Ok(())));
    }
    tx.commit().unwrap();
    let limit: i64 = state
        .db
        .query_row(&format!("PRAGMA hard_heap_limit={heap_bytes}"), [], |r| {
            r.get(0)
        })
        .unwrap();
    measured(&|_| {}, |meter| {
        state.acknowledge(
            record,
            1,
            &LogRecord::default(),
            decisions.into_iter().map(Ok),
            meter,
        )
    })
    .unwrap();
    limit
}

/// Isolate the cost of snapshot and rollback from walking the source and replaying the log.
#[test]
#[ignore = "measures the online backup of 500,000 synthetic completed file receipts"]
fn half_million_snapshot_cost() {
    let dir = tempfile::tempdir().unwrap();
    let key = LocalKey::from_bytes(&[7; 32]);
    let mut state = State::open(dir.path(), [1; 16], &key).unwrap();
    state
        .db
        .execute_batch(
            "
        BEGIN;
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500000)
        INSERT INTO sources(id,vault,path) SELECT i,zeroblob(16),
            CAST(printf('/media/photos/%03d/IMG_%08d.jpg',i/1000,i) AS BLOB) FROM n;
        INSERT INTO imported SELECT id,4194304,'1730000000000000000',randomblob(16),
            zeroblob(8),randomblob(16),zeroblob(32),zeroblob(16),0 FROM sources;
        COMMIT; PRAGMA wal_checkpoint(TRUNCATE);
    ",
        )
        .unwrap();
    let bytes = |name| fs::metadata(dir.path().join(name)).unwrap().len();
    let start = std::time::Instant::now();
    let snapshot = state.snapshot(&key).unwrap();
    eprintln!(
        "snapshot {:?}; main={} scratch={}",
        start.elapsed(),
        bytes("writer.db"),
        bytes(SNAPSHOT_NAME)
    );
    state
        .db
        .execute(
            "INSERT INTO sources(vault,path) VALUES(zeroblob(16),x'01')",
            [],
        )
        .unwrap();
    let start = std::time::Instant::now();
    state.restore_snapshot(&snapshot, &key).unwrap();
    eprintln!(
        "restore {:?}; wal={}",
        start.elapsed(),
        bytes("writer.db-wal")
    );
    assert_eq!(
        state
            .db
            .query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, u64>(0))
            .unwrap(),
        500_000
    );
    drop(snapshot);
    state.discard_if_settled().unwrap();
    assert!(!dir.path().join(SNAPSHOT_NAME).exists());
}
