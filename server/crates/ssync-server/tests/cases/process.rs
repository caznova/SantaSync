use super::*;
use std::{fs, os::unix::fs::PermissionsExt, process::Stdio, time::Instant};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
};

pub(super) fn command(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ssync-server"));
    cmd.env_remove("SSYNC_TOKENS_FILE")
        .env_remove("SSYNC_TOKENS")
        .env("SSYNC_DATA_DIR", dir)
        .env("SSYNC_LISTEN", "127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

pub(super) async fn start(cmd: &mut Command) -> (Child, BufReader<ChildStdout>, SocketAddr) {
    let mut child = cmd.spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    timeout(DEADLINE, stdout.read_line(&mut first))
        .await
        .unwrap()
        .unwrap();
    let addr: SocketAddr = first
        .strip_prefix("listening on ")
        .unwrap()
        .strip_suffix('\n')
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(addr.ip().to_string(), "127.0.0.1");
    assert_ne!(addr.port(), 0);
    assert_eq!(first, format!("listening on {addr}\n"));
    (child, stdout, addr)
}

pub(super) async fn signal(child: &Child, sig: &str) {
    let pid = child.id().unwrap();
    assert!(
        Command::new("/bin/kill")
            .args([sig, &pid.to_string()])
            .status()
            .await
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn rejects_missing_short_invalid_and_partly_invalid_token_sets_without_echoing_secrets() {
    let dir = tempdata();
    let file = dir.path().join("tokens");
    for (env, file_data) in [
        (None, None),
        (Some("superSecret"), None),
        (Some("0123456789abcdef0123456789abcde!"), None),
        (Some(TOKEN), Some("shortSecret")),
        (None, Some("# comment\n\n")),
        (Some("bad,also-bad"), Some(TOKEN)),
    ] {
        let mut cmd = command(dir.path());
        if let Some(value) = env {
            cmd.env("SSYNC_TOKENS", value);
        }
        if let Some(value) = file_data {
            fs::write(&file, value).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
            cmd.env("SSYNC_TOKENS_FILE", &file);
        }
        let out = timeout(DEADLINE, cmd.output()).await.unwrap().unwrap();
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!stderr.is_empty());
        for secret in [env, file_data].into_iter().flatten() {
            assert!(!stderr.contains(secret));
        }
    }
}

#[tokio::test]
async fn announces_once_combines_token_sources_and_finishes_active_put_on_sigterm() {
    let dir = tempdata();
    let data = dir.path().join("new").join("vault");
    let file = dir.path().join("tokens");
    let file_token = "T".repeat(32);
    let second_env = "z".repeat(33);
    fs::write(&file, format!(" \t# ignored\r\n\t \r\n {file_token}\t\r\n")).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let mut cmd = command(&dir.path().join("unused"));
    cmd.env("SSYNC_TOKENS", format!("{TOKEN},{second_env}"))
        .env("SSYNC_LISTEN", "127.0.0.1:1")
        .args(["--listen", "127.0.0.1:0", "--tokens-file"])
        .arg(&file)
        .arg("--data-dir")
        .arg(&data);
    let (child, mut stdout, addr) = start(&mut cmd).await;
    for token in [TOKEN, &second_env, &file_token] {
        send(
            client()
                .get(format!("http://{addr}/v1/stats"))
                .bearer_auth(token),
            200,
        )
        .await;
    }
    let bytes = vec![7; 1_000_000];
    let id = hash(&bytes);
    let mut socket = blob::partial_upload(addr, &data, &id).await;
    signal(&child, "-TERM").await;
    // Wait for listener closure while the known, partially sent PUT is active.
    timeout(DEADLINE, async {
        while tokio::net::TcpStream::connect(addr).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    socket.write_all(&bytes[4096..]).await.unwrap();
    let mut response = String::new();
    timeout(DEADLINE, socket.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 201"));
    let out = timeout(DEADLINE, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let mut extra = String::new();
    stdout.read_to_string(&mut extra).await.unwrap();
    assert!(extra.is_empty());
    let stderr = String::from_utf8(out.stderr).unwrap();
    for secret in [TOKEN, &second_env, &file_token] {
        assert!(!stderr.contains(secret));
    }
    assert!(!dir.path().join("unused").exists());
    let s = Running::start(&data).await;
    assert_eq!(
        send(s.get(&format!("blobs/{id}")), 200)
            .await
            .bytes()
            .await
            .unwrap(),
        bytes
    );
    s.stop().await;
}

#[tokio::test]
async fn lock_excludes_second_process_and_crash_recovery_preserves_acknowledged_data() {
    let dir = tempdata();
    let (mut child, _, addr) = start(command(dir.path()).env("SSYNC_TOKENS", TOKEN)).await;
    let bytes = b"durable before crash";
    let id = hash(bytes);
    let c = client();
    send(
        c.put(format!("http://{addr}/v1/blobs/{id}"))
            .bearer_auth(TOKEN)
            .body(bytes.as_slice()),
        201,
    )
    .await;
    send(
        c.put(format!("http://{addr}/v1/vault"))
            .bearer_auth(TOKEN)
            .header("if-none-match", "*")
            .body(bytes.as_slice()),
        201,
    )
    .await;
    assert_eq!(
        json_ok(
            c.post(format!("http://{addr}/v1/log"))
                .bearer_auth(TOKEN)
                .header("x-ssync-record-id", "00".repeat(16))
                .body(bytes.as_slice()),
            201
        )
        .await,
        json!({"seq":1})
    );
    let partial = hash(&vec![7; 1_000_000]);
    let socket = blob::partial_upload(addr, dir.path(), &partial).await;
    let denied = timeout(
        DEADLINE,
        command(dir.path()).env("SSYNC_TOKENS", TOKEN).output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!denied.status.success());
    assert!(denied.stdout.is_empty());
    assert!(String::from_utf8(denied.stderr).unwrap().contains("LOCK"));
    assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 1);
    child.kill().await.unwrap(); // SIGKILL this specific Child, without draining.
    drop(socket);
    assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 1);
    let s = Running::start(dir.path()).await;
    assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
    error(s.get(&format!("blobs/{partial}")), 404, "not_found").await;
    assert_eq!(
        send(s.get(&format!("blobs/{id}")), 200)
            .await
            .bytes()
            .await
            .unwrap(),
        bytes.as_slice()
    );
    assert_eq!(
        send(s.get("vault"), 200).await.bytes().await.unwrap(),
        bytes.as_slice()
    );
    assert_eq!(
        json_ok(
            s.post("log")
                .header("x-ssync-record-id", "00".repeat(16))
                .body(bytes.as_slice()),
            200
        )
        .await,
        json!({"seq":1})
    );
    let stats = json_ok(s.get("stats"), 200).await;
    assert_eq!(stats["log_bytes"], bytes.len());
    assert_eq!(stats["blob_count"], 1);
    s.stop().await;
}

#[tokio::test]
async fn never_initialize_next_to_existing_files_or_bootstrap_a_partial_schema() {
    for name in [
        "foreign-tmp",
        "sharded-blobs",
        "unrelated",
        "meta.sqlite",
        "bad-header",
    ] {
        let dir = tempdata();
        match name {
            "foreign-tmp" => {
                fs::create_dir(dir.path().join("tmp")).unwrap();
                fs::write(dir.path().join("tmp/foreign"), b"keep").unwrap();
            }
            "sharded-blobs" => fs::create_dir_all(dir.path().join("blobs/00")).unwrap(),
            "bad-header" => {
                Running::start(dir.path()).await.stop().await;
                fs::write(dir.path().join("journal"), b"broken").unwrap();
            }
            _ => fs::write(dir.path().join(name), []).unwrap(),
        }
        let result = Server::bind(
            dir.path(),
            "127.0.0.1:0".parse().unwrap(),
            Tokens::new([TOKEN]).unwrap(),
        )
        .await;
        let err = result.err().expect("must refuse incomplete directory");
        assert!(format!("{err:#}").contains(if name == "meta.sqlite" {
            name
        } else {
            "journal"
        }));
        if matches!(name, "foreign-tmp" | "sharded-blobs" | "unrelated") {
            assert!(!dir.path().join("journal").exists());
        }
    }
}

#[tokio::test]
async fn sigint_bounds_drain_time_for_stalled_request() {
    let dir = tempdata();
    let (mut child, _, addr) = start(command(dir.path()).env("SSYNC_TOKENS", TOKEN)).await;
    let socket = blob::partial_upload(addr, dir.path(), &hash(&vec![7; 1_000_000])).await;
    let before = Instant::now();
    signal(&child, "-INT").await;
    let status = timeout(Duration::from_secs(40), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.code(), Some(0));
    assert!(before.elapsed() >= Duration::from_secs(29));
    assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
    assert!(ssync_server::verify(dir.path()));
    drop(socket);
}
