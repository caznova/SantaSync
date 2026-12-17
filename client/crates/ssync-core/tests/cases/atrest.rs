//! CLIENT_API.md section 4: someone who copies data_dir/cache_dir learns no plaintext, and the
//! lock state machine. Child processes are this test binary re-executed, so kill -9 is real.
use super::*;
use ssync_core::{SsyncError, VaultState};
use ssync_net::CallKind;
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::SystemTime,
};

const PASSWORD: &str = "pass phrase";
const DEVICE: &str = "DEVICE-NAME-MARKER-3b1f";
const THAI: &str = "ความลับสุดยอด";
const NAME: &str = "SECRET-NAME-MARKER-91c4";
const BODY: &str = "SECRET-CONTENT-MARKER-5d2e";

fn needles(url: &str) -> Vec<String> {
    let mut v: Vec<String> = [
        THAI, NAME, BODY, DEVICE, TOKEN, TEST_TOKEN, PASSWORD, URL, url,
    ]
    .map(String::from)
    .into();
    if let Some(host) = url.strip_prefix("http://") {
        v.push(host.into());
    }
    v
}
/// Every byte of every file, the way a file manager or a copy to another machine sees it.
fn scan(root: &Path, needles: &[String]) {
    let forms: Vec<_> = needles
        .iter()
        .flat_map(|n| {
            [
                n.as_bytes().to_vec(),
                n.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                n.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            ]
        })
        .collect();
    let finders: Vec<_> = forms.iter().map(memchr::memmem::Finder::new).collect();
    let mut files = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            for n in needles {
                assert!(!name.contains(n.as_str()), "needle in a file name");
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            let data = fs::read(&path).unwrap();
            files += 1;
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            for (magic, what) in [
                (&b"SQLite format 3\0"[..], "SQLite"),
                (b"\xff\xd8\xff", "JPEG"),
                (b"\x89PNG\r\n\x1a\n", "PNG"),
            ] {
                assert!(!data.starts_with(magic), "{rel} is a plaintext {what}");
            }
            assert!(
                !(data.len() >= 12 && &data[4..8] == b"ftyp"),
                "{rel} is a plaintext MP4"
            );
            for (i, finder) in finders.iter().enumerate() {
                assert!(
                    finder.find(&data).is_none(),
                    "{rel} contains needle form #{i}"
                );
            }
        }
    }
    assert!(files > 0);
}
fn snapshot(root: &Path) -> BTreeMap<std::path::PathBuf, (Vec<u8>, SystemTime)> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                stack.push(path);
            } else {
                out.insert(
                    path.clone(),
                    (fs::read(&path).unwrap(), meta.modified().unwrap()),
                );
            }
        }
    }
    out
}

/// Names (Thai and ASCII markers) and file content markers, in many records and blobs.
fn populate(f: &Fixture, records: u64, per_record: u64, files: u64) {
    for r in 0..records {
        let ops = (0..per_record)
            .map(|i| {
                let n = 1000 + r * per_record + i;
                dir(n, 0, &format!("{THAI} {NAME} {n}"))
            })
            .collect();
        f.append(ops);
    }
    let mut ops = vec![dir(10, 0, &format!("{NAME} {THAI} pinned"))];
    for i in 0..files {
        let mut plain = format!("{BODY} file {i} ").repeat(CS / 20);
        plain.truncate(CS + 7);
        ops.push(file(
            100 + i,
            10,
            &format!("{THAI}-{NAME}-{i}.jpg"),
            f.info(plain.as_bytes(), (i == 0).then_some(JPEG)),
        ));
    }
    f.append(ops);
}

struct Http {
    f: Fixture,
    server: TestServer,
    session: Vec<u8>,
}
fn http(records: u64, per_record: u64, files: u64) -> Http {
    let f = Fixture::new();
    populate(&f, records, per_record, files);
    let server = TestServer::with_store(TEST_TOKEN, f.remote.clone()).unwrap();
    let v = f.open_http();
    v.configure(server.url().into(), TEST_TOKEN.into(), DEVICE.into())
        .unwrap();
    v.unlock_with_password(PASSWORD.into()).unwrap();
    let session = v.export_session_key().unwrap();
    Http { f, server, session }
}
impl Fixture {
    fn open_http(&self) -> Vault {
        Vault::open(
            self.tmp.path().join("data").to_str().unwrap().into(),
            self.tmp.path().join("cache").to_str().unwrap().into(),
        )
        .unwrap()
    }
}

/// Runs inside a re-executed test binary only.
#[test]
#[ignore = "child process of the kill -9 tests"]
fn child_process() {
    let Ok(root) = std::env::var("SSYNC_ATREST_CHILD") else {
        return;
    };
    let root = Path::new(&root);
    let mode = std::env::var("SSYNC_ATREST_MODE").unwrap();
    let wanted = if mode == "sync" {
        CallKind::ReadLog
    } else {
        CallKind::GetBlob
    };
    let count = AtomicUsize::new(0);
    let after = std::env::var("SSYNC_ATREST_AFTER")
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let remote =
        ssync_net::HttpRemote::new(&std::env::var("SSYNC_ATREST_URL").unwrap(), TEST_TOKEN)
            .unwrap();
    let tap = tap::Tap::new(remote, move |kind| {
        if kind == wanted && count.fetch_add(1, Ordering::SeqCst) + 1 == after {
            println!("RESPONSE_READY");
            std::io::stdout().flush().unwrap();
            loop {
                thread::park();
            }
        }
    })
    .cap_pages(256);
    let v = Vault::open_with_remote(
        root.join("data").to_str().unwrap().into(),
        root.join("cache").to_str().unwrap().into(),
        Box::new(tap),
    )
    .unwrap();
    v.unlock_with_session_key(hex::decode(std::env::var("SSYNC_ATREST_KEY").unwrap()).unwrap())
        .unwrap();
    match std::env::var("SSYNC_ATREST_MODE").unwrap().as_str() {
        "sync" => {
            v.sync_now().unwrap();
        }
        "export" => v
            .export_file(text(100), root.join("out").display().to_string())
            .unwrap(),
        _ => while !v.pin_download_step(CS as u64).unwrap().done {},
    }
    // The expected response boundary was not reached.
    std::process::exit(3);
}
fn kill_child(h: &Http, mode: &str, after: usize) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "atrest::child_process",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env("SSYNC_ATREST_CHILD", h.f.tmp.path())
        .env("SSYNC_ATREST_KEY", hex::encode(&h.session))
        .env("SSYNC_ATREST_MODE", mode)
        .env("SSYNC_ATREST_AFTER", after.to_string())
        .env("SSYNC_ATREST_URL", h.server.url())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    assert!(
        stdout
            .lines()
            .any(|line| line.unwrap().contains("RESPONSE_READY")),
        "{mode} child ended early"
    );
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn killed_export_writes_plaintext_only_at_named_destination() {
    let h = http(0, 0, 1);
    let v = h.f.open_http();
    v.unlock_with_session_key(h.session.clone()).unwrap();
    v.sync_now().unwrap();
    drop(v);
    kill_child(&h, "export", 2);
    let dest = h.f.tmp.path().join("out");
    let partial = fs::read(&dest).unwrap();
    assert_eq!(partial.len(), CS);
    assert!(partial.starts_with(BODY.as_bytes()));
    fs::remove_file(dest).unwrap();
    scan(h.f.tmp.path(), &needles(h.server.url()));
    assert_eq!(fs::read_dir(h.f.tmp.path()).unwrap().count(), 2); // just data and cache
}

#[test]
fn nothing_readable_on_disk_after_use_drop_and_kill_9() {
    let h = http(1200, 40, 40);
    let needles = needles(h.server.url());
    let all = |stage: &str| {
        eprintln!("scan: {stage}");
        scan(h.f.tmp.path(), &needles);
    };
    all("after configure and unlock");
    // SIGKILL with the third page held at the network boundary.
    kill_child(&h, "sync", 3);
    all("after kill -9 mid-sync");
    let v = h.f.open_http();
    v.unlock_with_session_key(h.session.clone()).unwrap();
    assert!((256 * 40..=512 * 40).contains(&v.child_count(ROOT_ID.into()).unwrap()));
    let gets = h.f.remote.call_count(CallKind::ReadLog);
    assert_eq!(v.sync_now().unwrap().applied_records, 1201);
    assert_eq!(h.f.remote.call_count(CallKind::ReadLog) - gets, 1);
    assert_eq!(v.search(NAME.into(), 0, 5).unwrap().len(), 5);
    assert_eq!(v.search(THAI.into(), 0, 1).unwrap().len(), 1);
    let pinned = text(10);
    v.set_pinned(pinned.clone(), true).unwrap();
    assert!(v.thumbnail(text(100)).unwrap().is_some());
    let first = v.read_file(text(101), 0, 64).unwrap();
    assert!(first.starts_with(BODY.as_bytes()));
    all("after sync, search, pin, thumbnail and read while open");
    drop(v);
    all("after drop");
    kill_child(&h, "pin", 10);
    all("after kill -9 mid-pin-download");
    let v = h.f.open_http();
    v.unlock_with_session_key(h.session.clone()).unwrap();
    while !v.pin_download_step(u64::MAX).unwrap().done {}
    let dest = h.f.tmp.path().join("exported");
    v.export_file(text(102), dest.to_str().unwrap().into())
        .unwrap();
    assert!(fs::read(&dest).unwrap().starts_with(BODY.as_bytes()));
    fs::remove_file(dest).unwrap(); // the one plaintext the caller asked for
    v.lock().unwrap();
    all("after full pin download and lock");
    assert_eq!(v.get_node(pinned), Err(SsyncError::Locked));
    let store = fs::read(h.f.tmp.path().join("data/store.db")).unwrap();
    assert!(store.len() > 1 << 20, "the index really is in store.db");
    assert_eq!(
        fs::read(h.f.tmp.path().join("data/header")).unwrap(),
        h.f.remote.get_vault().unwrap().unwrap().bytes
    );
}

#[test]
fn server_header_annotations_never_reach_disk() {
    let marker = "SERVER-ANNOTATION-6cbed5".to_string();
    for fresh in [true, false] {
        let f = Fixture::new();
        let v = f.open();
        let setup = || v.configure(URL.into(), TOKEN.into(), DEVICE.into());
        if !fresh {
            setup().unwrap();
            v.unlock_with_password(PASSWORD.into()).unwrap();
        }
        let canonical = SECRETS.0.to_json().unwrap();
        let mut annotated: serde_json::Value = serde_json::from_slice(&canonical).unwrap();
        annotated["deployment"] = serde_json::json!(marker);
        f.remote
            .replace_vault(
                &serde_json::to_vec(&annotated).unwrap(),
                &f.remote.get_vault().unwrap().unwrap().etag,
            )
            .unwrap();
        if fresh {
            if setup().is_ok() {
                let _ = v.unlock_with_password(PASSWORD.into());
            }
        } else {
            let _ = v.sync_now();
            scan(f.tmp.path(), std::slice::from_ref(&marker));
            let _ = setup();
        }
        scan(f.tmp.path(), std::slice::from_ref(&marker));
        let path = f.tmp.path().join("data/header");
        if path.exists() {
            assert_eq!(fs::read(path).unwrap(), canonical);
        }
    }
}

#[test]
fn fts5_trigram_under_sqlcipher() {
    let (f, v) = Fixture::configured();
    f.append(vec![
        dir(1, 0, "ภาพถ่ายทะเล"),
        dir(2, 0, "Holiday Photos"),
        dir(3, 0, "ทะเลสาบ"),
    ]);
    v.sync_now().unwrap();
    let names = |q: &str| {
        let mut n: Vec<_> = v
            .search(q.into(), 0, 10)
            .unwrap()
            .into_iter()
            .map(|n| n.name)
            .collect();
        n.sort();
        n
    };
    assert_eq!(names("ทะเล"), ["ทะเลสาบ", "ภาพถ่ายทะเล"]);
    assert_eq!(names("DAY pho"), ["Holiday Photos"]);
    let db = f.db();
    let cipher: String = db
        .query_row("PRAGMA cipher_version", [], |r| r.get(0))
        .unwrap();
    assert!(cipher.starts_with('4'), "{cipher}");
    db.execute_batch("INSERT INTO names(names,rank) VALUES('integrity-check',1)")
        .unwrap();
}

#[test]
fn wrong_keys_read_nothing_and_modify_nothing() {
    let (f, v) = Fixture::configured();
    f.append(vec![dir(1, 0, NAME)]);
    v.sync_now().unwrap();
    v.lock().unwrap();
    let data = f.tmp.path().join("data");
    let before = snapshot(f.tmp.path());
    let (_, other_master, other_recovery) = VaultHeader::create("other").unwrap();
    assert_eq!(
        v.unlock_with_password("not the password".into()),
        Err(SsyncError::WrongPassword)
    );
    assert_eq!(
        v.unlock_with_recovery_key(other_recovery.to_text().to_string()),
        Err(SsyncError::WrongPassword)
    );
    for key in [vec![0; 32], other_master.as_bytes().to_vec()] {
        assert_eq!(
            v.unlock_with_session_key(key),
            Err(SsyncError::WrongPassword)
        );
    }
    assert!(matches!(
        v.unlock_with_session_key(vec![1; 31]),
        Err(SsyncError::InvalidArgument(_))
    ));
    assert_eq!(v.state(), VaultState::Locked);
    for r in [
        v.get_node(text(1)).map(drop),
        v.search(NAME.into(), 0, 1).map(drop),
        v.storage_stats().map(drop),
        v.sync_now().map(drop),
        v.export_session_key().map(drop),
        v.configure(URL.into(), TOKEN.into(), "x".into()),
    ] {
        assert_eq!(r, Err(SsyncError::Locked));
    }
    assert_eq!(
        before,
        snapshot(f.tmp.path()),
        "a failed unlock modified a file"
    );
    // Raw SQLCipher with a wrong key reads nothing either.
    let wrong = rusqlite::Connection::open(data.join("store.db")).unwrap();
    wrong
        .execute_batch(&format!(
            "PRAGMA key = \"x'{}'\"; PRAGMA cipher_page_size=16384;",
            "00".repeat(32)
        ))
        .unwrap();
    assert!(
        wrong
            .query_row("SELECT count(*) FROM sqlite_schema", [], |r| r
                .get::<_, i64>(0))
            .is_err()
    );
    drop(wrong);
    v.unlock_with_password(PASSWORD.into()).unwrap();
    assert_eq!(v.get_node(text(1)).unwrap().name, NAME);
}

#[test]
fn flipped_byte_in_store_is_corrupt_and_never_recreated() {
    for offset in [200usize, 16384 + 900] {
        let (f, v) = Fixture::configured();
        f.append(vec![dir(1, 0, NAME)]);
        v.sync_now().unwrap();
        let session = v.export_session_key().unwrap();
        drop(v);
        // Fast session close leaves committed pages in the WAL. Damage the
        // authoritative page, not an obsolete main-file copy shadowed by it.
        f.db()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let path = f.tmp.path().join("data/store.db");
        let mut bytes = fs::read(&path).unwrap();
        bytes[offset] ^= 1;
        fs::write(&path, &bytes).unwrap();
        let v = f.open();
        assert_eq!(v.state(), VaultState::Locked);
        let mut result = v.unlock_with_password(PASSWORD.into());
        let opened = result.is_ok();
        if opened {
            // Page 1 authenticated; the damaged page fails when it is read.
            result = v.child_count(ROOT_ID.into()).map(drop);
        }
        assert!(
            matches!(result, Err(SsyncError::Corrupt(_))),
            "offset {offset}: {result:?}"
        );
        v.lock().unwrap();
        if offset < 16384 {
            // A session key cannot tell damage from a wrong key.
            assert_eq!(
                v.unlock_with_session_key(session),
                Err(SsyncError::WrongPassword)
            );
        }
        assert_eq!(fs::read(&path).unwrap(), bytes, "store.db silently changed");
    }
}

#[test]
fn incomplete_configured_pair_is_corrupt_not_reinitialized() {
    for damage in [
        "empty",
        "partial-page",
        "lost-pages",
        "missing-table",
        "settings",
        "empty-header",
    ] {
        let (f, v) = Fixture::configured();
        drop(v);
        let data = f.tmp.path().join("data");
        let store = data.join("store.db");
        match damage {
            "empty" => fs::write(&store, []).unwrap(),
            "partial-page" => fs::OpenOptions::new()
                .write(true)
                .open(&store)
                .unwrap()
                .set_len(20000)
                .unwrap(),
            "lost-pages" => fs::OpenOptions::new()
                .write(true)
                .open(&store)
                .unwrap()
                .set_len(fs::metadata(&store).unwrap().len() - 16384)
                .unwrap(),
            "missing-table" => f.db().execute_batch("DROP TABLE chunks").unwrap(),
            "settings" => f.db().execute_batch("DELETE FROM config").unwrap(),
            _ => fs::write(data.join("header"), []).unwrap(),
        }
        let before = fs::read(&store).unwrap();
        let header = fs::read(data.join("header")).unwrap();
        let v = f.open();
        assert_eq!(v.state(), VaultState::Locked);
        let result = v.unlock_with_recovery_key(SECRETS.2.to_text().to_string());
        assert!(
            matches!(result, Err(SsyncError::Corrupt(_))),
            "{damage}: {result:?}"
        );
        assert_eq!(
            v.configure(URL.into(), TOKEN.into(), DEVICE.into()),
            Err(SsyncError::Locked)
        );
        assert_eq!(fs::read(store).unwrap(), before);
        assert_eq!(fs::read(data.join("header")).unwrap(), header);
    }
}

#[test]
fn missing_header_or_store_and_legacy_files() {
    for missing in ["header", "store.db"] {
        let (f, v) = Fixture::configured();
        drop(v);
        let data = f.tmp.path().join("data");
        fs::remove_file(data.join(missing)).unwrap();
        let before = snapshot(f.tmp.path());
        let v = f.open();
        assert_eq!(v.state(), VaultState::NotConfigured, "{missing} missing");
        assert_eq!(
            v.unlock_with_password(PASSWORD.into()),
            Err(SsyncError::NotConfigured)
        );
        assert_eq!(
            before,
            snapshot(f.tmp.path()),
            "open/unlock must leave the survivor"
        );
        v.configure(URL.into(), TOKEN.into(), DEVICE.into())
            .unwrap();
        assert_eq!(v.state(), VaultState::Locked);
        assert!(!data.join("header").exists() && !data.join("store.db").exists());
        v.unlock_with_password(PASSWORD.into()).unwrap();
        assert_eq!(v.state(), VaultState::Unlocked);
    }
    for legacy in ["index.sqlite", "writer.sqlite"] {
        let (f, v) = Fixture::configured();
        drop(v);
        let path = f.tmp.path().join("cache").join(legacy);
        fs::write(&path, b"old").unwrap();
        let before = snapshot(f.tmp.path());
        let err = Vault::open_with_remote(
            f.tmp.path().join("data").to_str().unwrap().into(),
            f.tmp.path().join("cache").to_str().unwrap().into(),
            Box::new(f.remote.clone()),
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains(legacy), "{err}");
        assert_eq!(before, snapshot(f.tmp.path()), "nothing is deleted");
    }
}

#[test]
fn unlock_does_not_create_a_missing_configured_file_or_clobber_a_surprise_file() {
    let (f, v) = Fixture::configured();
    v.lock().unwrap();
    let store = f.tmp.path().join("data/store.db");
    fs::remove_file(&store).unwrap();
    assert!(matches!(
        v.unlock_with_password(PASSWORD.into()),
        Err(SsyncError::Corrupt(_))
    ));
    assert!(!store.exists());
    drop(v);
    // Explicit configure removes the remaining header; from here settings are pending.
    let v = f.open();
    v.configure(URL.into(), TOKEN.into(), DEVICE.into())
        .unwrap();
    fs::write(&store, b"not an empty slot").unwrap();
    assert!(matches!(
        v.unlock_with_password(PASSWORD.into()),
        Err(SsyncError::Corrupt(_))
    ));
    assert_eq!(fs::read(store).unwrap(), b"not an empty slot");
    assert!(!f.tmp.path().join("data/header").exists());
}

#[test]
fn configure_on_fresh_vault_stays_in_memory_until_unlock() {
    let f = Fixture::new();
    let v = f.open();
    v.configure(URL.into(), TOKEN.into(), DEVICE.into())
        .unwrap();
    let data = f.tmp.path().join("data");
    assert_eq!(v.state(), VaultState::Locked);
    assert!(!data.join("store.db").exists() && !data.join("header").exists());
    // A session key cannot be checked against the header, so it never creates the store.
    assert_eq!(
        v.unlock_with_session_key(SECRETS.1.as_bytes().to_vec()),
        Err(SsyncError::WrongPassword)
    );
    assert_eq!(
        v.unlock_with_password("wrong".into()),
        Err(SsyncError::WrongPassword)
    );
    assert!(!data.join("store.db").exists());
    drop(v);
    let v = f.open();
    assert_eq!(v.state(), VaultState::NotConfigured);
    v.configure(URL.into(), TOKEN.into(), DEVICE.into())
        .unwrap();
    v.unlock_with_password(PASSWORD.into()).unwrap();
    assert!(data.join("store.db").exists() && data.join("header").exists());
    // Reset works while locked and leaves nothing behind but the lock file.
    v.lock().unwrap();
    v.reset().unwrap();
    assert_eq!(v.state(), VaultState::NotConfigured);
    let left: Vec<_> = fs::read_dir(&data)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(left, [".ssync-vault.lock"]);
}

#[test]
fn lock_during_read_sync_and_pin_download() {
    let f = Fixture::new();
    populate(&f, 300, 40, 30);
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), DEVICE.into())
        .unwrap();
    v.unlock_with_password(PASSWORD.into()).unwrap();
    v.sync_now().unwrap();
    v.set_pinned(text(10), true).unwrap();
    for round in 0..5 {
        let rx = gate.arm(&[CallKind::GetBlob, CallKind::ReadLog]);
        let mut workers = Vec::new();
        for job in 0..3 {
            let v = v.clone();
            workers.push(thread::spawn(move || {
                let run = || match job {
                    0 => v.sync_now().map(drop),
                    1 => v.read_file(text(100 + round), 0, 100).map(drop),
                    _ => v.pin_download_step(CS as u64).map(drop),
                };
                for _ in 0..4 {
                    assert_eq!(run(), Err(SsyncError::Locked));
                }
            }));
        }
        let holds: Vec<_> = (0..3).map(|_| rx.recv().unwrap().1).collect();
        v.lock().unwrap();
        gate.disarm();
        for go in holds {
            go.send(()).unwrap();
        }
        for w in workers {
            w.join().unwrap();
        }
        if round < 4 {
            v.unlock_with_password(PASSWORD.into()).unwrap();
        }
    }
    assert_eq!(v.sync_now(), Err(SsyncError::Locked));
    assert_eq!(v.pin_download_step(1), Err(SsyncError::Locked));
    v.unlock_with_password(PASSWORD.into()).unwrap();
    v.sync_now().unwrap();
    while !v.pin_download_step(u64::MAX).unwrap().done {}
    assert!(
        v.read_file(text(100), 0, 64)
            .unwrap()
            .starts_with(BODY.as_bytes())
    );
}
