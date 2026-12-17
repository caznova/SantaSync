use super::*;
use std::{fs, io::Write, os::unix::fs::symlink, process::Stdio};

#[tokio::test]
async fn verify_rejects_invalid_sidecars_and_tmp_shape() {
    let dir = tempfile::tempdir().unwrap();
    Running::start(dir.path()).await.stop().await;
    let verify = || {
        let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_ssync-server"));
        c.args(["verify", "--data-dir"]).arg(dir.path());
        c
    };
    let tmp = dir.path().join("tmp");
    fs::remove_dir(&tmp).unwrap();
    fs::write(&tmp, b"file").unwrap();
    assert!(!verify().status().await.unwrap().success());
    fs::remove_file(&tmp).unwrap();
    fs::create_dir(&tmp).unwrap();
}

#[tokio::test]
async fn verify_refuses_scratch_alias_before_checking_a_clean_directory() {
    let dir = tempfile::tempdir().unwrap();
    Running::start(dir.path()).await.stop().await;
    let tmp = dir.path().join("tmp");
    let ext = tempfile::tempdir().unwrap();
    let alias = ext.path().join("alias");
    symlink(&tmp, &alias).unwrap();
    let before = fs::metadata(&tmp).unwrap().modified().unwrap();
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_ssync-server"))
        .args(["verify", "--data-dir"])
        .arg(dir.path())
        .env("TMPDIR", alias)
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(before, fs::metadata(tmp).unwrap().modified().unwrap());
}

#[tokio::test]
async fn failed_ready_announcement_leaves_journal_unchanged() {
    let dir = tempdata();
    let root = dir.path();
    let (mut child, _, addr) =
        process::start(process::command(root).env("SSYNC_TOKENS", TOKEN)).await;
    create_header(addr).await;
    child.kill().await.unwrap();
    let before = ["journal"].map(|p| fs::read(root.join(p)).unwrap());
    assert!(!before[0].is_empty());
    if !rustix::process::geteuid().is_root() {
        use std::os::unix::fs::PermissionsExt;
        let orig = fs::metadata(root).unwrap().permissions();
        fs::set_permissions(root, fs::Permissions::from_mode(0o555)).unwrap();
        let (r, w) = std::io::pipe().unwrap();
        drop(r);
        let out = timeout(
            DEADLINE,
            process::command(root)
                .env("SSYNC_TOKENS", TOKEN)
                .stdout(Stdio::from(w))
                .spawn()
                .unwrap()
                .wait_with_output(),
        )
        .await
        .unwrap()
        .unwrap();
        fs::set_permissions(root, orig).unwrap();
        assert!(!out.status.success());
        for (p, bytes) in ["journal"].into_iter().zip(&before) {
            assert!(
                fs::read(root.join(p)).unwrap() == *bytes,
                "changed {p} under read-only parent"
            );
        }
    }
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = timeout(
        DEADLINE,
        process::command(root)
            .env("SSYNC_TOKENS", TOKEN)
            .stdout(Stdio::from(writer))
            .spawn()
            .unwrap()
            .wait_with_output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!out.status.success());
    for (p, bytes) in ["journal"].into_iter().zip(before) {
        assert!(fs::read(root.join(p)).unwrap() == bytes, "changed {p}");
    }
}

#[tokio::test]
async fn verify_closed_output_exits_without_panicking_and_unlocks() {
    let dir = tempfile::tempdir().unwrap();
    Running::start(dir.path()).await.stop().await;
    let shard = dir.path().join("blobs/00/00");
    fs::create_dir_all(&shard).unwrap();
    for n in 1..128 {
        fs::write(shard.join(format!("{n:064x}")), b"wrong hash").unwrap();
    }
    // Close the only reader before spawning, independent of process scheduling.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_ssync-server"));
    let out = timeout(
        DEADLINE,
        cmd.args(["verify", "--data-dir"])
            .arg(dir.path())
            .stdout(Stdio::from(writer))
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
            .wait_with_output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("panicked"));
    fs::File::open(dir.path().join("LOCK"))
        .unwrap()
        .try_lock()
        .unwrap();
}

#[tokio::test]
async fn serve_checks_current_header_and_verify_checks_history() {
    let dir = tempdata();
    let s = Running::start(dir.path()).await;
    let first = send(s.put("vault").header("if-none-match", "*").body("one"), 201).await;
    send(
        s.put("vault")
            .header("if-match", &first.headers()["etag"])
            .body("two"),
        200,
    )
    .await;
    s.stop().await;
    let (child, _, addr) =
        process::start(process::command(dir.path()).env("SSYNC_TOKENS", TOKEN)).await;
    let path = dir.path().join("journal");
    let mut bytes = fs::read(&path).unwrap();
    let current = bytes.len() - 32 - 3;
    assert_eq!(&bytes[current..current + 3], b"two");
    bytes[current] ^= 1;
    fs::write(&path, &bytes).unwrap();
    error(
        client()
            .get(format!("http://{addr}/v1/vault"))
            .bearer_auth(TOKEN),
        500,
        "internal",
    )
    .await;
    process::signal(&child, "-TERM").await;
    let out = child.wait_with_output().await.unwrap();
    let log = String::from_utf8(out.stderr).unwrap();
    assert_eq!(log.lines().count(), 1);
    assert!(
        log.contains(
            "method=GET path=/v1/vault status=500 cause=stored vault header ETag mismatch"
        )
    );
    // Restore the last frame, damage only its predecessor: verify must see
    // the later valid version, not mistake two corrupt frames for one tail.
    bytes[current] ^= 1;
    let first = 9 + 28 + 32 + 9 + 24 + 40;
    assert_eq!(&bytes[first..first + 3], b"one");
    bytes[first] ^= 1;
    fs::write(path, bytes).unwrap();
    assert!(!ssync_server::verify(dir.path()));
}

#[tokio::test]
async fn concurrent_repair_replaces_truncated_blob_once_updates_bytes() {
    let dir = tempdata();
    let bytes = vec![b'f'; 70 * 1024];
    let id = hash(&bytes);
    let route = format!("blobs/{id}");
    let s = Running::start(dir.path()).await;
    send(s.put(&route).body(bytes.clone()), 201).await;
    s.stop().await;
    let file = dir
        .path()
        .join("blobs")
        .join(&id[..2])
        .join(&id[2..4])
        .join(&id);
    fs::File::create(file).unwrap().write_all(b"f").unwrap();
    let (child, _, addr) =
        process::start(process::command(dir.path()).env("SSYNC_TOKENS", TOKEN)).await;
    let c = client();
    let url = format!("http://{addr}/v1/{route}");
    let retry = || send(c.put(&url).bearer_auth(TOKEN).body(bytes.clone()), 200);
    tokio::join!(retry(), retry());
    assert_eq!(
        send(c.get(&url).bearer_auth(TOKEN), 200)
            .await
            .bytes()
            .await
            .unwrap(),
        bytes.as_slice()
    );
    let stats = json_ok(
        c.get(format!("http://{addr}/v1/stats")).bearer_auth(TOKEN),
        200,
    )
    .await;
    assert_eq!(stats["blob_count"], 1);
    assert_eq!(stats["blob_bytes"], bytes.len());
    process::signal(&child, "-TERM").await;
    let out = child.wait_with_output().await.unwrap();
    assert_eq!(
        String::from_utf8(out.stderr)
            .unwrap()
            .matches("replaced damaged blob")
            .count(),
        1
    );
    assert!(ssync_server::verify(dir.path()));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn unremovable_spills_have_zero_payload_and_are_not_acknowledged() {
    struct Reset(std::path::PathBuf);
    impl Drop for Reset {
        fn drop(&mut self) {
            assert!(
                std::process::Command::new("chflags")
                    .arg("nouappnd")
                    .arg(&self.0)
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let tmp = dir.path().join("tmp");
    assert!(
        std::process::Command::new("chflags")
            .arg("uappnd")
            .arg(&tmp)
            .status()
            .unwrap()
            .success()
    );
    let reset = Reset(tmp.clone());
    let vault_bytes = vec![0; 25000];
    // Loose blobs (>= 64 KiB) always spill to `tmp/`; micro blobs stage in
    // bounded memory unless the global cap is full.
    let blob_bytes = vec![0; 65_536];
    for (req, body) in [
        (s.put("vault").header("if-none-match", "*"), vault_bytes),
        (s.put(&format!("blobs/{}", hash(&blob_bytes))), blob_bytes),
    ] {
        error(req.body(body), 500, "internal").await;
        for file in fs::read_dir(&tmp).unwrap() {
            assert_eq!(file.unwrap().metadata().unwrap().len(), 0);
        }
    }
    drop(reset);
    assert_eq!(
        json_ok(s.get("stats"), 200).await["vault_initialized"],
        false
    );
    s.stop().await;
}
