use super::*;
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

#[test]
fn parallel_restore_reverifies_completed_files_after_sigkill() {
    let lab = Lab::traced();
    lab.init();
    let source = lab.path("source");
    fs::create_dir(&source).unwrap();
    for i in 0..32 {
        pattern(&source.join(format!("file-{i:02}")), 256 << 10, i);
    }
    lab.run(
        "writer",
        PASS,
        &["import", arg(&source), "--no-thumbs"],
        true,
    );
    lab.setup("reader", "join", PASS, true);
    let destination = lab.path("output");
    let args = ["get", "/", arg(&destination), "--jobs", "8", "--resume"];
    let trace = lab.trace.as_ref().unwrap();
    trace.drain();
    let gate = lab.gate("GET", 1);
    let start = Instant::now();
    let mut child = lab
        .cmd("reader", PASS, &args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    gate.wait(&mut child);
    let stage = lab.path("output.ssync-part/payload");
    let completed = loop {
        let completed: Vec<_> = fs::read_dir(&stage)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        if !completed.is_empty() {
            break completed;
        }
        if start.elapsed() > Duration::from_secs(30) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("no other worker completed while one GET was blocked");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    child.kill().unwrap();
    child.wait().unwrap();
    gate.release();
    assert!(!destination.exists());
    let (tampered, original) = {
        let path = stage.join(&completed[0]);
        let original = fs::read(&path).unwrap();
        let mut damaged = original.clone();
        damaged[0] ^= 255;
        fs::write(&path, &damaged).unwrap();
        let refusal = lab.run("reader", PASS, &args, false);
        assert!(refusal.stderr.contains("staged file failed verification"));
        assert_eq!(fs::read(&path).unwrap(), damaged);
        assert!(!destination.exists());
        (path, original)
    };
    fs::write(tampered, original).unwrap();
    trace.drain();
    let start = Instant::now();
    let resumed = lab.run("reader", PASS, &args, true);
    let get_ms = start.elapsed().as_millis();
    let skipped: u64 = resumed
        .stdout
        .trim()
        .split("verified_skipped=")
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    assert!(skipped as usize >= completed.len());
    for entry in fs::read_dir(&source).unwrap() {
        let entry = entry.unwrap();
        assert_eq!(
            fs::read(entry.path()).unwrap(),
            fs::read(destination.join(entry.file_name())).unwrap()
        );
    }
    let reads = trace
        .drain()
        .into_iter()
        .filter(|(method, path)| method == "GET" && path.starts_with("/v1/blobs/"))
        .count();
    assert!(!lab.path("output.ssync-part").exists());
    println!(
        "C6_RESTORE files=32 bytes={} jobs=8 durable_before_kill={} verified_skipped={skipped} resumed_get_requests={reads} resume_ms={get_ms}",
        32 << 18,
        completed.len()
    );
}

#[test]
fn watch_sigint_cancels_and_drains_cleanly() {
    let lab = Lab::new();
    lab.init();
    let source = lab.path("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("one.txt"), b"watch interrupt fixture").unwrap();
    let mut child = lab
        .cmd("writer", PASS, &["watch", arg(&source), "--interval", "30"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (send, recv) = mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if send.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let first = recv.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(first.contains("added=1"), "{first}");
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(child.id() as i32).unwrap(),
        rustix::process::Signal::INT,
    )
    .unwrap();
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "watch exited with {status}");
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "watch did not stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    reader.join().unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn watch_selects_and_mirrors_files_without_overwriting_remote_changes() {
    let lab = Lab::new();
    lab.init();
    let source = lab.path("source");
    fs::create_dir_all(source.join("selected/.git")).unwrap();
    fs::create_dir_all(source.join("selected/node_modules")).unwrap();
    fs::create_dir(source.join("other")).unwrap();
    for name in [
        "selected/.git/config",
        "selected/node_modules/dep",
        "selected/.DS_Store",
        "selected/skip.tmp",
        "other/out",
    ] {
        fs::write(source.join(name), b"must not upload").unwrap();
    }
    let file = source.join("selected/first.txt");
    let removed = source.join("selected/remove.txt");
    fs::write(&file, b"folder_C6_CONTENT_MARKER").unwrap();
    fs::write(&removed, b"doomed").unwrap();
    symlink(&lab.token, source.join("selected/secret-link")).unwrap();
    let watch = [
        "watch",
        arg(&source),
        "--include",
        "selected",
        "--exclude",
        "**/*.tmp",
        "--interval",
        "1",
    ];
    let mut child = lab
        .cmd("writer", PASS, &watch)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (send, recv) = mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if send.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let start = Instant::now();
    let capture = (|| -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let first = recv.recv_timeout(Duration::from_secs(30))?;
        fs::write(&file, b"edited content")?;
        fs::remove_file(&removed)?;
        let second = recv.recv_timeout(Duration::from_secs(30))?;
        fs::rename(&file, source.join("selected/renamed.txt"))?;
        let third = recv.recv_timeout(Duration::from_secs(30))?;
        Ok(vec![first, second, third])
    })();
    child.kill().unwrap();
    child.wait().unwrap();
    reader.join().unwrap();
    let phases = capture.unwrap();
    assert!(phases[0].contains("added=2"), "{phases:?}");
    assert!(
        phases[1].contains("edited=1 renamed=0 deleted=1"),
        "{phases:?}"
    );
    assert!(
        phases[2].contains("edited=0 renamed=1 deleted=0"),
        "{phases:?}"
    );
    println!(
        "C6_WATCH {} elapsed_ms={}",
        phases.join(" | "),
        start.elapsed().as_millis()
    );

    lab.setup("reader", "join", PASS, true);
    let dest = lab.path("restored");
    lab.run(
        "reader",
        PASS,
        &["get", "/", arg(&dest), "--jobs", "8"],
        true,
    );
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);
    assert_eq!(fs::read_dir(dest.join("selected")).unwrap().count(), 1);
    assert_eq!(
        fs::read(dest.join("selected/renamed.txt")).unwrap(),
        b"edited content"
    );

    let source2 = lab.path("independent");
    fs::create_dir_all(source2.join("selected")).unwrap();
    fs::write(source2.join("selected/renamed.txt"), b"edited content").unwrap();
    let out = lab.run("reader", PASS, &["sync-folder", arg(&source2)], false);
    assert!(out.stderr.contains("local addition conflicts"));

    let db = ssync_core::open_store_read_only(
        &lab.path("writer"),
        &lab.header().open_with_password(PASS).unwrap().local_key(),
    )
    .unwrap();
    let (id, seq): (Vec<u8>, u64) = db
        .query_row(
            "SELECT id,seq FROM nodes WHERE visible=1 AND name='renamed.txt'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let header = lab.header();
    let key = header.open_with_password(PASS).unwrap().log_key();
    let record = ssync_format::LogRecord {
        device_id: vec![17; 16],
        device_counter: 1,
        device_name: "independent".into(),
        created_at_ms: 0,
        ops: vec![ssync_format::Op::remove(id.try_into().unwrap(), seq)],
    };
    let rid = [77; 16];
    let bytes = ssync_format::seal_record(&key, header.vault_id(), &rid, &record).unwrap();
    lab.server.store().append_log(&rid, &bytes, None).unwrap();
    fs::write(
        source.join("selected/renamed.txt"),
        b"local independent edit",
    )
    .unwrap();
    let out = lab.run(
        "writer",
        PASS,
        &[
            "sync-folder",
            arg(&source),
            "--include",
            "selected",
            "--exclude",
            "**/*.tmp",
        ],
        false,
    );
    assert!(out.stderr.contains("local edit conflicts"));
    assert_eq!(
        fs::read(source.join("selected/renamed.txt")).unwrap(),
        b"local independent edit"
    );
    let bytes = fs::read(lab.path("writer/store.db")).unwrap();
    for needle in ["selected/renamed.txt", "folder_C6_CONTENT_MARKER"] {
        assert!(!bytes.windows(needle.len()).any(|b| b == needle.as_bytes()));
    }
}

#[test]
fn checkpoint_gc_and_scrub_are_callable_on_cli() {
    let lab = Lab::new();
    lab.server
        .store()
        .set_storage_features(Some(ssync_net::StorageFeatures {
            checkpoint: true,
            max_checkpoint_bytes: Some(ssync_net::MAX_CHECKPOINT_BYTES as u64),
            gc: None,
        }));
    lab.init();
    let source = lab.path("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("test.txt"), b"checkpoint cli fixture").unwrap();
    lab.run("writer", PASS, &["sync-folder", arg(&source)], true);
    assert!(
        lab.run("writer", PASS, &["checkpoint"], true)
            .stdout
            .contains("Published")
    );
    let out = lab.run(
        "trusted",
        PASS,
        &[
            "join",
            "--server",
            lab.server.url(),
            "--token-file",
            arg(&lab.token),
            "--trust-checkpoint",
        ],
        true,
    );
    assert!(out.stdout.contains("applied_records=0"));
    // The slot is current, so the opt-in policy publishes nothing.
    let out = lab.run("trusted", PASS, &["sync", "--auto-checkpoint"], true);
    assert!(!out.stdout.contains("checkpoint"), "{}", out.stdout);
    assert!(
        lab.run("trusted", PASS, &["gc"], true)
            .stdout
            .contains("gc preview")
    );
    assert!(
        lab.run("trusted", PASS, &["gc", "plan"], false)
            .stderr
            .contains("does not support GC plans")
    );
    assert!(
        lab.run("trusted", PASS, &["scrub"], true)
            .stdout
            .contains("bad_files=0")
    );
    assert!(
        lab.run("trusted", PASS, &["scrub", "--status"], true)
            .stdout
            .contains("corrupt_count=")
    );
}
