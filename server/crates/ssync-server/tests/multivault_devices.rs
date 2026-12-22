#![forbid(unsafe_code)]

use std::{
    fs, net::SocketAddr, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration,
};

use reqwest::{Client, Method, RequestBuilder};
use serde_json::{Value, json};
use ssync_server::{OpsConfig, Server, StorageConfig, Tokens, VaultConfig};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::oneshot,
    task::{JoinHandle, JoinSet},
    time::timeout,
};

const ROOT: &str = "root-TestBearer_0123456789_-abcdefghijklmnopqrstuvwxyz";
const WORK: &str = "work-TestBearer_0123456789_-abcdefghijklmnopqrstuvwxyz";
const PERSONAL: &str = "personal-TestBearer_0123456789_-abcdefghijklmnopqrstuvw";
const DEADLINE: Duration = Duration::from_secs(15);

struct Running {
    client: Client,
    addr: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

impl Running {
    async fn start(root: Option<(&Path, StorageConfig)>, named: Vec<VaultConfig>) -> Self {
        let primary = root.map(|(dir, storage)| (dir.to_owned(), policy(ROOT), storage));
        let listen = "127.0.0.1:0".parse().unwrap();
        let server =
            Server::bind_vaults(primary, named, listen, OpsConfig::default(), |_| Ok(())).await;
        let server = server.unwrap();
        let addr = server.local_addr().unwrap();
        let (stop, rx) = oneshot::channel();
        let task = tokio::spawn(server.serve(async {
            let _ = rx.await;
        }));
        Self {
            client: client(),
            addr,
            stop,
            task,
        }
    }

    async fn stop(self) {
        self.stop.send(()).unwrap();
        drop(self.client);
        let served = timeout(DEADLINE, self.task).await.expect("graceful stop");
        served.unwrap().unwrap();
    }

    fn req(&self, method: Method, path: &str, token: &str) -> RequestBuilder {
        self.anon(method, path).bearer_auth(token)
    }

    fn anon(&self, method: Method, path: &str) -> RequestBuilder {
        self.client
            .request(method, format!("http://{}{path}", self.addr))
    }

    async fn get(&self, path: &str, token: &str) -> Value {
        call(self.req(Method::GET, path, token), 200).await
    }

    async fn init(&self, prefix: &str, token: &str) {
        let req = self.req(Method::PUT, &format!("{prefix}/v1/vault"), token);
        call(req.header("if-none-match", "*").body("wrapped"), 201).await;
    }

    fn blob(&self, prefix: &str, token: &str, data: &[u8]) -> RequestBuilder {
        let path = format!("{prefix}/v1/blobs/{}", blake3::hash(data).to_hex());
        self.req(Method::PUT, &path, token).body(data.to_vec())
    }

    fn append(&self, prefix: &str, token: &str, id: u128, data: &[u8]) -> RequestBuilder {
        self.req(Method::POST, &format!("{prefix}/v1/log"), token)
            .header("x-ssync-record-id", format!("{id:032x}"))
            .body(data.to_vec())
    }

    async fn pair(&self, prefix: &str, token: &str, role: &str) -> Value {
        let path = format!("{prefix}/v1/devices/pairings");
        let req = self.req(Method::POST, &path, token);
        call(req.json(&json!({"role": role})), 201).await
    }

    fn claim(&self, prefix: &str, code: &Value, name: &str) -> RequestBuilder {
        self.anon(Method::POST, &format!("{prefix}/v1/devices/pairings/claim"))
            .json(&json!({"pairing_code": code, "device_name": name}))
    }
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .http1_only()
        .timeout(DEADLINE)
        .build()
        .unwrap()
}

fn policy(token: &str) -> ssync_server::Policy {
    Tokens::new([token]).unwrap().into()
}

fn vault(id: &str, dir: &Path, token: &str, storage: StorageConfig) -> VaultConfig {
    VaultConfig {
        id: id.to_owned(),
        data_dir: dir.to_owned(),
        policy: policy(token),
        storage,
    }
}

fn with_devices() -> StorageConfig {
    StorageConfig {
        enable_devices: true,
        ..Default::default()
    }
}

fn with_quota(bytes: u64) -> StorageConfig {
    StorageConfig {
        quota_bytes: Some(bytes),
        ..Default::default()
    }
}

/// The JSON reply, or null for an empty or non-JSON body.
async fn call(req: RequestBuilder, status: u16) -> Value {
    let r = req.send().await.unwrap();
    let (got, url) = (r.status().as_u16(), r.url().clone());
    let body = r.bytes().await.unwrap();
    let text = String::from_utf8_lossy(&body);
    assert_eq!(got, status, "{url}: {text}");
    serde_json::from_slice(&body).unwrap_or_default()
}

fn has(body: &Value, cap: &str) -> bool {
    let caps = body["capabilities"].as_array().unwrap();
    caps.iter().any(|c| c == cap)
}

fn find<'a>(list: &'a Value, id: &str) -> Option<&'a Value> {
    let devices = list["devices"].as_array().unwrap();
    devices.iter().find(|d| d["device_id"] == id)
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn binary() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ssync-server"));
    for (key, _) in std::env::vars().filter(|(k, _)| k.starts_with("SSYNC_")) {
        cmd.env_remove(key);
    }
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

async fn verify(dir: &Path) {
    let mut cmd = binary();
    let out = cmd.args(["verify", "--data-dir"]).arg(dir).output();
    let out = out.await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn defaults_expose_nothing_new_and_an_existing_store_gains_devices_cleanly() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("data");

    let s = Running::start(Some((&dir, StorageConfig::default())), vec![]).await;
    s.init("", ROOT).await;
    call(s.blob("", ROOT, b"kept"), 201).await;
    let caps = json!([
        "batch_blobs",
        "fetch_batch",
        "blob_16m_framed",
        "packfile",
        "h2"
    ]);
    assert_eq!(
        call(s.anon(Method::GET, "/v1/health"), 200).await,
        json!({"status":"ok","protocol":1,"protocol_revision":3,"capabilities":caps})
    );
    let stats = s.get("/v1/stats", ROOT).await;
    assert_eq!(stats["capabilities"], caps);
    assert!(stats.get("quota_bytes").is_none() && stats.get("used_bytes").is_none());
    for (method, path) in [
        (Method::GET, "/v1/devices"),
        (Method::POST, "/v1/devices/pairings"),
        (Method::POST, "/v1/devices/pairings/claim"),
        (Method::DELETE, "/v1/devices/dev_0"),
    ] {
        call(s.anon(method.clone(), path), 401).await;
        call(s.req(method, path, ROOT), 404).await;
    }
    s.stop().await;
    assert!(!dir.join("devices").exists());
    verify(&dir).await;

    let s = Running::start(Some((&dir, with_devices())), vec![]).await;
    assert!(has(
        &call(s.anon(Method::GET, "/v1/health"), 200).await,
        "devices"
    ));
    let pairing = s.pair("", ROOT, "rw").await;
    let device = call(s.claim("", &pairing["pairing_code"], "laptop"), 200).await;
    let stats = s.get("/v1/stats", text(&device["token"])).await;
    assert_eq!(stats["blob_count"], 1);
    s.stop().await;

    let registry = dir.join("devices/registry.json");
    assert_eq!(
        (mode(&dir.join("devices")), mode(&registry)),
        (0o700, 0o600)
    );
    let saved = fs::read_to_string(&registry).unwrap();
    assert!(saved.contains(text(&device["device_id"])));
    assert!(!saved.contains(text(&device["token"])));
    assert!(!saved.contains(text(&pairing["pairing_code"])));
    verify(&dir).await;

    let s = Running::start(Some((&dir, StorageConfig::default())), vec![]).await;
    call(s.req(Method::GET, "/v1/stats", text(&device["token"])), 401).await;
    s.stop().await;
}

#[tokio::test]
async fn vaults_are_isolated_and_behave_like_the_root() {
    let temp = tempfile::tempdir().unwrap();
    let dir = |name: &str| temp.path().join(name);
    let s = Running::start(
        Some((&dir("root"), StorageConfig::default())),
        vec![
            vault("work", &dir("work"), WORK, with_devices()),
            vault("personal", &dir("personal"), PERSONAL, with_quota(1000)),
        ],
    )
    .await;
    let vaults = [
        ("", ROOT),
        ("/vaults/work", WORK),
        ("/vaults/personal", PERSONAL),
    ];
    for (i, (prefix, token)) in vaults.into_iter().enumerate() {
        let health = call(s.anon(Method::GET, &format!("{prefix}/v1/health")), 200).await;
        assert!(has(&health, "multivault"));
        assert_eq!(has(&health, "devices"), i == 1);
        assert_eq!(has(&health, "quota"), i == 2);
        s.init(prefix, token).await;
        for n in 0..=i {
            let data = format!("{prefix} blob {n}");
            call(s.blob(prefix, token, data.as_bytes()), 201).await;
        }
        call(s.append(prefix, token, 1, b"entry"), 201).await;
        call(s.req(Method::GET, &format!("{prefix}/v1/nope"), token), 404).await;
        call(s.anon(Method::GET, &format!("{prefix}/v1/stats")), 401).await;
        for (_, other) in vaults.iter().filter(|v| v.1 != token) {
            let stats = format!("{prefix}/v1/stats");
            call(s.req(Method::GET, &stats, other), 401).await;
        }
    }
    for (i, (prefix, token)) in vaults.into_iter().enumerate() {
        let stats = s.get(&format!("{prefix}/v1/stats"), token).await;
        assert_eq!(stats["blob_count"], i + 1);
        assert_eq!(stats["log_head"], 1);
    }
    let foreign = blake3::hash(b"/vaults/work blob 0").to_hex();
    for (prefix, token, status) in [
        ("/vaults/work", WORK, 200),
        ("", ROOT, 404),
        ("/vaults/personal", PERSONAL, 404),
    ] {
        let path = format!("{prefix}/v1/blobs/{foreign}");
        call(s.req(Method::GET, &path, token), status).await;
    }

    // Write checks and disabled extensions use the unprefixed route.
    let pairing = s.pair("/vaults/work", WORK, "ro").await;
    let code = &pairing["pairing_code"];
    let reader = call(s.claim("/vaults/work", code, "reader"), 200).await;
    let token = text(&reader["token"]);
    s.get("/vaults/work/v1/stats", token).await;
    call(s.blob("/vaults/work", token, b"denied"), 403).await;
    call(s.append("/vaults/work", token, 2, b"denied"), 403).await;
    call(s.req(Method::GET, "/v1/stats", token), 401).await;
    let claim = s.claim("/vaults/personal", code, "x").bearer_auth(PERSONAL);
    call(claim, 404).await;
    call(s.req(Method::GET, "/vaults/none/v1/stats", ROOT), 404).await;
    s.stop().await;
}

#[tokio::test]
async fn replication_is_per_vault_and_pulls_through_the_prefix() {
    let temp = tempfile::tempdir().unwrap();
    let dir = |name: &str| temp.path().join(name);
    let replicated = StorageConfig {
        enable_replication: true,
        ..Default::default()
    };
    let s = Running::start(
        Some((&dir("root"), StorageConfig::default())),
        vec![vault("work", &dir("work"), WORK, replicated)],
    )
    .await;
    s.init("/vaults/work", WORK).await;
    call(s.blob("/vaults/work", WORK, b"replicated"), 201).await;
    call(s.append("/vaults/work", WORK, 1, b"entry"), 201).await;
    call(s.req(Method::GET, "/v1/replication/manifest", ROOT), 404).await;

    let token_file = dir("token");
    fs::write(&token_file, WORK).unwrap();
    fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();
    let pull = ssync_server::replicate(ssync_server::Replicate {
        from: format!("http://{}/vaults/work", s.addr),
        token_file,
        data_dir: dir("replica"),
        tls_ca: None,
        follow: None,
    });
    timeout(DEADLINE, pull).await.unwrap().unwrap();
    s.stop().await;
    verify(&dir("replica")).await;
}

#[tokio::test]
async fn invalid_vault_sets_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("a");
    fs::create_dir(&dir).unwrap();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    let v = |id: &str, dir: &Path| vault(id, dir, WORK, StorageConfig::default());
    let long = "a".repeat(33);
    for named in [
        vec![],
        vec![v("v1", &dir)],
        vec![v("v2", &dir)],
        vec![v("", &dir)],
        vec![v("-a", &dir)],
        vec![v("A", &dir)],
        vec![v("a/b", &dir)],
        vec![v(&long, &dir)],
        vec![v("a", &dir), v("a", &temp.path().join("b"))],
        vec![v("a", &dir), v("b", &link)],
    ] {
        let listen = "127.0.0.1:0".parse().unwrap();
        let bound = Server::bind_vaults(None, named, listen, OpsConfig::default(), |_| Ok(()));
        assert!(bound.await.is_err());
    }
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}

#[tokio::test]
async fn quota_holds_under_concurrency_and_retries_stay_free() {
    const QUOTA: u64 = 1000;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("data");
    let s = Running::start(Some((&dir, with_quota(QUOTA))), vec![]).await;
    s.init("", ROOT).await;
    let first = [b'f'; 300];
    call(s.blob("", ROOT, &first), 201).await;
    call(s.append("", ROOT, 0, &[b'l'; 100]), 201).await;
    let stats = s.get("/v1/stats", ROOT).await;
    assert!(has(&stats, "quota"));
    assert_eq!(stats["quota_bytes"], QUOTA);
    assert_eq!(stats["used_bytes"], 400);

    let mut writes = JoinSet::new();
    for n in 0..20u8 {
        let data = [n; 100];
        let mut batch = blake3::hash(&[n + 100; 100]).as_bytes().to_vec();
        batch.extend(100u32.to_be_bytes());
        batch.extend([n + 100; 100]);
        let batch = s
            .req(Method::POST, "/v1/blobs/batch", ROOT)
            .header("content-type", "application/vnd.ssync.blob-batch")
            .body(batch);
        for req in [
            s.blob("", ROOT, &data),
            s.append("", ROOT, u128::from(n) + 1, &data),
            batch,
        ] {
            writes.spawn(async move { req.send().await.unwrap().status().as_u16() });
        }
    }
    let statuses = writes.join_all().await;
    let stored = statuses.iter().filter(|s| matches!(s, 200 | 201)).count() as u64;
    let refused = statuses.iter().filter(|s| **s == 507).count();
    assert_eq!(stored as usize + refused, statuses.len(), "{statuses:?}");
    let stats = s.get("/v1/stats", ROOT).await;
    let used = stats["used_bytes"].as_u64().unwrap();
    assert_eq!(used, 400 + 100 * stored);
    assert!(used <= QUOTA);
    assert_eq!(
        used,
        stats["blob_bytes"].as_u64().unwrap() + stats["log_bytes"].as_u64().unwrap()
    );

    let rest = vec![b'r'; (QUOTA - used) as usize];
    if !rest.is_empty() {
        call(s.blob("", ROOT, &rest), 201).await;
    }
    let refused = call(s.blob("", ROOT, b"x"), 507).await;
    assert_eq!(refused["error"]["code"], "insufficient_storage");
    call(s.append("", ROOT, 99, b"x"), 507).await;
    let vault = s.req(Method::PUT, "/v1/vault", ROOT);
    call(vault.header("if-none-match", "*").body("x"), 507).await;
    call(s.blob("", ROOT, &first), 200).await;
    call(s.append("", ROOT, 0, &[b'l'; 100]), 200).await;
    assert_eq!(s.get("/v1/stats", ROOT).await["used_bytes"], QUOTA);
    s.stop().await;
}

#[tokio::test]
async fn pair_claim_sync_list_revoke_and_restart() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("data");
    let s = Running::start(Some((&dir, with_devices())), vec![]).await;
    s.init("", ROOT).await;

    let pairing = s.pair("", ROOT, "rw").await;
    let code = &pairing["pairing_code"];
    assert_eq!(text(code).len(), 48);
    assert_eq!(text(&pairing["pairing_id"]).len(), 21);
    call(s.claim("", code, "bad name"), 400).await;
    call(s.claim("", &json!("wrong"), "phone"), 401).await;
    let huge = json!("x".repeat(4096));
    call(s.claim("", &huge, "phone"), 413).await;
    // Exactly one of several racing claims wins the code.
    let mut claims = JoinSet::new();
    for _ in 0..8 {
        let req = s.claim("", code, "phone");
        claims.spawn(async move {
            let r = req.send().await.unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap())
        });
    }
    let mut claims = claims.join_all().await;
    claims.sort_by_key(|c| c.0);
    assert_eq!(claims.iter().filter(|c| c.0 == 401).count(), 7);
    let (status, phone) = claims.swap_remove(0);
    assert_eq!(status, 200);
    assert_eq!(phone["device_name"], "phone");
    assert_eq!(phone["role"], "rw");
    let (phone_id, phone_token) = (text(&phone["device_id"]), text(&phone["token"]));
    assert_eq!((phone_id.len(), phone_token.len()), (20, 48));

    let list = s.get("/v1/devices", phone_token).await;
    let row = find(&list, phone_id).unwrap();
    assert_eq!(row["created_at_ms"], phone["created_at_ms"]);
    assert_eq!(row["last_sync_at_ms"], Value::Null);
    assert_eq!(
        (&row["is_current"], &row["revocable"]),
        (&json!(true), &json!(true))
    );
    let sync = s.append("", phone_token, 1, b"entry");
    call(sync.header("x-ssync-device", "my-phone"), 201).await;
    let list = s.get("/v1/devices", ROOT).await;
    let row = find(&list, phone_id).unwrap();
    let synced = row["last_sync_at_ms"].as_u64().unwrap();
    assert!(synced >= phone["created_at_ms"].as_u64().unwrap());
    assert_eq!(row["is_current"], false);
    let fixed = list["devices"].as_array().unwrap();
    let fixed = fixed.iter().find(|d| d["revocable"] == false).unwrap();
    assert_eq!(fixed["is_current"], true);
    assert_eq!(fixed["created_at_ms"], Value::Null);
    let static_path = format!("/v1/devices/{}", text(&fixed["device_id"]));
    call(s.req(Method::DELETE, &static_path, ROOT), 403).await;
    call(s.req(Method::DELETE, "/v1/devices/dev_0", ROOT), 404).await;

    let pairing = s.pair("", phone_token, "ro").await;
    let tablet = call(s.claim("", &pairing["pairing_code"], "tablet"), 200).await;
    let (tablet_id, tablet_token) = (text(&tablet["device_id"]), text(&tablet["token"]));
    let phone_path = format!("/v1/devices/{phone_id}");
    let tablet_path = format!("/v1/devices/{tablet_id}");
    call(s.req(Method::DELETE, &phone_path, tablet_token), 403).await;
    let pair = s.req(Method::POST, "/v1/devices/pairings", tablet_token);
    call(pair.json(&json!({})), 403).await;

    // Revocation wakes an in-flight long poll well before its own timeout.
    let wait = s.req(
        Method::GET,
        "/v1/log/wait?after=1&timeout_s=30",
        tablet_token,
    );
    let poll = tokio::spawn(async move { wait.send().await.unwrap().status().as_u16() });
    timeout(DEADLINE, async {
        while s.get("/v1/stats", ROOT).await["waiting_polls"] == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        call(s.req(Method::DELETE, &tablet_path, ROOT), 200).await,
        json!({"revoked": true, "device_id": tablet_id})
    );
    let woken = timeout(Duration::from_secs(5), poll).await.unwrap();
    assert_eq!(woken.unwrap(), 401);
    call(s.req(Method::GET, "/v1/stats", tablet_token), 401).await;
    call(s.req(Method::DELETE, &tablet_path, ROOT), 404).await;
    s.stop().await;

    let s = Running::start(Some((&dir, with_devices())), vec![]).await;
    let list = s.get("/v1/devices", phone_token).await;
    assert!(find(&list, tablet_id).is_none());
    assert_eq!(find(&list, phone_id).unwrap()["last_sync_at_ms"], synced);
    call(s.req(Method::GET, "/v1/stats", tablet_token), 401).await;
    call(s.append("", phone_token, 2, b"entry"), 201).await;
    s.stop().await;
}

#[tokio::test]
async fn pairings_are_bounded() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("data");
    let s = Running::start(Some((&dir, with_devices())), vec![]).await;
    for _ in 0..32 {
        s.pair("", ROOT, "ro").await;
    }
    let pair = || s.req(Method::POST, "/v1/devices/pairings", ROOT);
    call(pair().json(&json!({})), 429).await;
    call(pair().json(&json!({"role": "admin"})), 400).await;
    s.stop().await;
}

async fn spawn(cmd: &mut Command) -> (Child, SocketAddr) {
    let mut child = cmd.spawn().unwrap();
    let mut line = String::new();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let read = timeout(DEADLINE, stdout.read_line(&mut line));
    read.await.unwrap().unwrap();
    let addr = line.trim().strip_prefix("listening on ");
    let addr = addr.expect("readiness line").parse().unwrap();
    (child, addr)
}

#[tokio::test]
async fn command_line_serves_named_vaults_without_a_data_dir() {
    let temp = tempfile::tempdir().unwrap();
    let path = |name: &str| temp.path().join(name).to_str().unwrap().to_owned();
    let tokens = path("tokens");
    fs::write(&tokens, WORK).unwrap();
    fs::set_permissions(&tokens, fs::Permissions::from_mode(0o600)).unwrap();
    let config = path("vaults.json");
    let vaults = json!({"vaults": [{
        "id": "work", "data_dir": path("work"), "quota_bytes": null,
        "tokens_file": tokens, "enable_devices": true, "enable_replication": true,
    }]});
    fs::write(&config, vaults.to_string()).unwrap();
    let personal = format!("personal={}:quota=500", path("personal"));
    let args = [
        "--listen",
        "127.0.0.1:0",
        "--vault",
        &personal,
        "--vaults-config",
        &config,
    ];

    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
    let mut cmd = binary();
    let refused = cmd.args(args).env("SSYNC_TOKENS", PERSONAL).output();
    let refused = timeout(DEADLINE, refused).await.unwrap().unwrap();
    assert!(!refused.status.success(), "readable config must be refused");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();

    let (mut child, addr) = spawn(binary().args(args).env("SSYNC_TOKENS", PERSONAL)).await;
    let get = |path: &str, token: &str| {
        let url = format!("http://{addr}{path}");
        client().get(url).bearer_auth(token)
    };
    let stats = call(get("/vaults/personal/v1/stats", PERSONAL), 200).await;
    assert_eq!(stats["quota_bytes"], 500);
    assert!(!has(&stats, "devices"));
    let stats = call(get("/vaults/work/v1/stats", WORK), 200).await;
    assert!(has(&stats, "devices") && stats.get("quota_bytes").is_none());
    let health = call(get("/vaults/work/v1/health", WORK), 200).await;
    assert!(has(&health, "replication"));
    let health = call(get("/vaults/personal/v1/health", PERSONAL), 200).await;
    assert!(!has(&health, "replication"));
    call(get("/vaults/work/v1/stats", PERSONAL), 401).await;
    call(get("/v1/stats", PERSONAL), 404).await;

    let pid = child.id().unwrap().to_string();
    let kill = Command::new("/bin/kill").args(["-TERM", &pid]).status();
    assert!(kill.await.unwrap().success());
    let status = timeout(DEADLINE, child.wait()).await.unwrap().unwrap();
    assert!(status.success());

    let mut cmd = binary();
    let none = cmd.env("SSYNC_TOKENS", ROOT).output();
    let none = timeout(DEADLINE, none).await.unwrap().unwrap();
    assert!(!none.status.success(), "a vault is required");
}
