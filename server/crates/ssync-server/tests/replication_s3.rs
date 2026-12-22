//! Pull replication and S3 backup/restore, end to end over real sockets.
#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use ssync_server::{
    Replicate, Server, StorageConfig, Tokens, replicate,
    s3::{self, Credentials, hmac_sha256, sha256, sign_v4},
    verify_with_options,
};
use tokio::sync::oneshot;

const RW: &str = "rw-token-aaaaaaaaaaaaaaaaaaaaaaaa";
const ACCESS: &str = "AKIDEXAMPLE";
const SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";

fn sha_hex(data: &[u8]) -> String {
    hex::encode(sha256(data))
}

#[test]
fn sha256_and_hmac_match_published_vectors() {
    for (input, digest) in [
        (
            &b""[..],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            b"abc",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        ),
        (
            &[b'a'; 1_000_000],
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0",
        ),
    ] {
        assert_eq!(sha_hex(input), digest);
    }
    // RFC 4231 cases 1, 2 and 6 (a key longer than one block).
    for (key, data, mac) in [
        (
            &[0x0b; 20][..],
            &b"Hi There"[..],
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        ),
        (
            b"Jefe",
            b"what do ya want for nothing?",
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
        ),
        (
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First",
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
        ),
    ] {
        assert_eq!(hex::encode(hmac_sha256(key, data)), mac);
    }
}

#[test]
fn sigv4_matches_the_aws_examples() {
    let empty = sha_hex(b"");
    // aws-sig-v4-test-suite: get-vanilla.
    let auth = sign_v4(
        &Credentials {
            access_key_id: ACCESS,
            secret_access_key: SECRET,
            region: "us-east-1",
            service: "service",
        },
        "GET",
        "/",
        "",
        &[
            ("host", "example.amazonaws.com"),
            ("x-amz-date", "20150830T123600Z"),
        ],
        &empty,
        "20150830T123600Z",
    );
    assert_eq!(
        auth,
        "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request,\
         SignedHeaders=host;x-amz-date,\
         Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
    );
    // The S3 API reference's GET Object and PUT Object examples.
    let s3 = Credentials {
        access_key_id: "AKIAIOSFODNN7EXAMPLE",
        secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        region: "us-east-1",
        service: "s3",
    };
    let (host, date) = ("examplebucket.s3.amazonaws.com", "20130524T000000Z");
    let get = sign_v4(
        &s3,
        "GET",
        "/test.txt",
        "",
        &[
            ("host", host),
            ("range", "bytes=0-9"),
            ("x-amz-content-sha256", &empty),
            ("x-amz-date", date),
        ],
        &empty,
        date,
    );
    assert!(
        get.ends_with("=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"),
        "{get}"
    );
    let body = sha_hex(b"Welcome to Amazon S3.");
    let put = sign_v4(
        &s3,
        "PUT",
        "/test%24file.text",
        "",
        &[
            ("date", "Fri, 24 May 2013 00:00:00 GMT"),
            ("host", host),
            ("x-amz-content-sha256", &body),
            ("x-amz-date", date),
            ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
        ],
        &body,
        date,
    );
    assert!(
        put.ends_with("=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"),
        "{put}"
    );
}

struct Running {
    addr: SocketAddr,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Running {
    async fn start(dir: &Path, enable_replication: bool) -> Self {
        Self::start_with(dir, enable_replication, None).await
    }

    async fn start_with(dir: &Path, enable_replication: bool, s3: Option<s3::Config>) -> Self {
        let config = StorageConfig {
            enable_checkpoint: true,
            checkpoint_publishers: Some(Tokens::new([RW]).unwrap()),
            enable_replication,
            ..Default::default()
        };
        let any = "127.0.0.1:0".parse().unwrap();
        let mut server =
            Server::bind_with_config(dir, any, Tokens::new([RW]).unwrap(), config, |_| Ok(()))
                .await
                .unwrap();
        if let Some(s3) = s3 {
            server = server.with_s3_backup(s3, Duration::from_secs(3600));
        }
        let addr = server.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.serve(async move {
            let _ = stopped.await;
        }));
        Self { addr, stop, task }
    }

    async fn stop(self) {
        self.stop.send(()).unwrap();
        self.task.await.unwrap().unwrap();
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .request(method, self.url(path))
            .bearer_auth(RW)
    }

    async fn get(&self, path: &str) -> (StatusCode, HeaderMap, Bytes) {
        let r = self.request(Method::GET, path).send().await.unwrap();
        (r.status(), r.headers().clone(), r.bytes().await.unwrap())
    }

    async fn json(&self, path: &str) -> serde_json::Value {
        let (status, _, body) = self.get(path).await;
        assert_eq!(status, 200);
        serde_json::from_slice(&body).unwrap()
    }

    async fn put_blob(&self, bytes: Vec<u8>) -> String {
        let id = blake3::hash(&bytes).to_hex().to_string();
        let r = self.request(Method::PUT, &format!("/v1/blobs/{id}"));
        assert_eq!(r.body(bytes).send().await.unwrap().status(), 201);
        id
    }

    async fn put_vault(&self, body: Vec<u8>, etag: Option<&str>) -> String {
        let r = self.request(Method::PUT, "/v1/vault");
        let r = match etag {
            None => r.header("if-none-match", "*"),
            Some(tag) => r.header("if-match", tag),
        };
        let r = r.body(body).send().await.unwrap();
        assert!(r.status().is_success());
        r.headers()["etag"].to_str().unwrap().to_owned()
    }

    async fn append(&self, seq: u64, etag: &str) {
        let r = self
            .request(Method::POST, "/v1/log")
            .header("content-type", "application/octet-stream")
            .header("x-ssync-device", "replica-tests")
            .header("x-ssync-vault-etag", etag)
            .header("x-ssync-expect-head", (seq - 1).to_string())
            .header("x-ssync-record-id", format!("{seq:032x}"))
            .body(record(seq))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);
    }

    async fn checkpoint(&self, seq: u64, etag: &str, body: &'static [u8], prior: Option<&str>) {
        let r = self
            .request(Method::PUT, "/v1/checkpoint")
            .header("content-type", "application/octet-stream")
            .header("x-ssync-checkpoint-seq", seq.to_string())
            .header("x-ssync-vault-etag", etag)
            .header("x-ssync-prefix", prefix(seq));
        let r = match prior {
            None => r.header("if-none-match", "*"),
            Some(tag) => r.header("if-match", tag),
        };
        let r = r.body(body).send().await.unwrap();
        assert!(r.status().is_success(), "{}", r.status());
    }
}

fn record(seq: u64) -> Vec<u8> {
    vec![seq as u8; 100 + seq as usize]
}

fn prefix(seq: u64) -> String {
    let mut d = blake3::hash(b"ssync/checkpoint-prefix/1");
    for n in 1..=seq {
        let body = record(n);
        let mut h = blake3::Hasher::new();
        h.update(d.as_bytes());
        h.update(&n.to_be_bytes());
        h.update(&(body.len() as u32).to_be_bytes());
        h.update(&u128::from(n).to_be_bytes());
        h.update(&body);
        d = h.finalize();
    }
    d.to_hex().to_string()
}

fn private_dir(parent: &Path, name: &str) -> PathBuf {
    let dir = parent.join(name);
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn private_file(parent: &Path, name: &str, text: &str) -> PathBuf {
    let path = parent.join(name);
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

/// One loose and three packed blobs, two records, a vault and a checkpoint.
async fn seed(primary: &Running) -> (Vec<String>, String) {
    let etag = primary.put_vault(vec![1; 64], None).await;
    let mut ids = vec![primary.put_blob(vec![7; 200_000]).await];
    for n in 0..3u8 {
        ids.push(primary.put_blob(vec![n; 1000 + usize::from(n)]).await);
    }
    primary.append(1, &etag).await;
    primary.append(2, &etag).await;
    primary.checkpoint(2, &etag, b"checkpoint one", None).await;
    (ids, etag)
}

/// Same journal and checkpoint bytes, and the same blobs when served.
async fn assert_equivalent(primary: &Path, copy: &Path, ids: &[String]) {
    assert!(verify_with_options(copy, true));
    for file in ["journal", "checkpoints/current"] {
        assert_eq!(
            std::fs::read(primary.join(file)).unwrap(),
            std::fs::read(copy.join(file)).unwrap(),
            "{file}"
        );
    }
    let served = Running::start(copy, true).await;
    let manifest = served.json("/v1/replication/manifest").await;
    let listed: Vec<_> = manifest["blobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["id"].as_str().unwrap().to_owned())
        .collect();
    let mut expected = ids.to_vec();
    expected.sort();
    assert_eq!(listed, expected);
    for id in ids {
        let (status, _, body) = served.get(&format!("/v1/blobs/{id}")).await;
        assert_eq!(status, 200);
        assert_eq!(blake3::hash(&body).to_hex().as_str(), id);
    }
    // It accepts new writes, i.e. it is a primary and not only readable.
    served.put_blob(b"written after promotion".to_vec()).await;
    served.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn replication_surface_is_opt_in_paged_and_bounded() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = private_dir(tmp.path(), "primary");
    let off = Running::start(&dir, false).await;
    let path = "/v1/replication/manifest";
    assert_eq!(off.get(path).await.0, 404);
    assert_eq!(off.get("/v1/replication/journal?offset=0").await.0, 404);
    assert_eq!(reqwest::get(off.url(path)).await.unwrap().status(), 401);
    let health = off.json("/v1/health").await;
    assert!(!health.to_string().contains("replication"));
    off.stop().await;

    let on = Running::start(&dir, true).await;
    for route in ["/v1/health", "/v1/stats"] {
        let caps = on.json(route).await["capabilities"].clone();
        assert!(caps.as_array().unwrap().contains(&"replication".into()));
    }
    let fresh = on.json(path).await;
    assert_eq!(fresh["vault_initialized"], false);
    assert_eq!(fresh["vault_etag"], serde_json::Value::Null);
    let (mut ids, etag) = seed(&on).await;
    ids.sort();
    let mut paged = Vec::new();
    let mut query = String::from("?limit=1");
    loop {
        let m = on.json(&format!("{path}{query}")).await;
        assert_eq!(m["log_head"], 2);
        assert_eq!(m["has_checkpoint"], true);
        assert_eq!(m["vault_etag"], etag.trim_matches('"'));
        paged.push(m["blobs"][0]["id"].as_str().unwrap().to_owned());
        let Some(next) = m["next_after"].as_str() else {
            break;
        };
        query = format!("?limit=1&after={next}");
    }
    assert_eq!(paged, ids);
    for bad in ["?limit=0", "?limit=4097", "?after=zz"] {
        assert_eq!(on.get(&format!("{path}{bad}")).await.0, 400, "{bad}");
    }

    let journal = std::fs::read(dir.join("journal")).unwrap();
    let route = "/v1/replication/journal?offset=";
    let (status, headers, body) = on.get(&format!("{route}5&max_bytes=50")).await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "application/octet-stream");
    assert_eq!(
        headers["x-ssync-journal-len"].to_str().unwrap(),
        journal.len().to_string()
    );
    assert_eq!(body, journal[5..55]);
    let end = journal.len();
    let (status, _, body) = on.get(&format!("{route}{end}")).await;
    assert_eq!((status.as_u16(), body.len()), (200, 0));
    assert_eq!(on.get(&format!("{route}{}", end + 1)).await.0, 416);
    for bad in ["0&max_bytes=0", "0&max_bytes=4194305", "x"] {
        assert_eq!(on.get(&format!("{route}{bad}")).await.0, 400, "{bad}");
    }
    on.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn replica_catches_up_verifies_and_boots_as_primary() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = private_dir(tmp.path(), "primary");
    let replica = tmp.path().join("replica");
    let token = private_file(tmp.path(), "token", &format!("{RW}\n"));
    let primary = Running::start(&dir, true).await;
    let pull = |to: &Path, from: &Running| {
        replicate(Replicate {
            from: from.url(""),
            token_file: token.clone(),
            data_dir: to.to_owned(),
            tls_ca: None,
            follow: None,
        })
    };
    let (mut ids, etag) = seed(&primary).await;
    pull(&replica, &primary).await.unwrap();
    let mode = std::fs::metadata(&replica).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    assert!(verify_with_options(&replica, true));

    // The delta: new blobs, a vault replacement, records and a checkpoint.
    ids.push(primary.put_blob(vec![9; 70_000]).await);
    ids.push(primary.put_blob(b"small delta".to_vec()).await);
    let etag = primary.put_vault(vec![2; 80], Some(&etag)).await;
    primary.append(3, &etag).await;
    let (_, headers, _) = primary.get("/v1/checkpoint").await;
    let prior = headers["etag"].to_str().unwrap().to_owned();
    primary
        .checkpoint(3, &etag, b"checkpoint two", Some(&prior))
        .await;
    pull(&replica, &primary).await.unwrap();
    // A pass with nothing to do is also a success.
    pull(&replica, &primary).await.unwrap();

    // A different primary, even a longer one, never extends this replica.
    let other = private_dir(tmp.path(), "other");
    let stranger = Running::start(&other, true).await;
    let tag = stranger.put_vault(vec![3; 64], None).await;
    for seq in 1..=9 {
        stranger.append(seq, &tag).await;
    }
    let before = std::fs::read(replica.join("journal")).unwrap();
    let refused = pull(&replica, &stranger).await.unwrap_err();
    assert!(format!("{refused:#}").contains("diverged"), "{refused:#}");
    assert_eq!(std::fs::read(replica.join("journal")).unwrap(), before);
    stranger.stop().await;
    primary.stop().await;

    assert_equivalent(&dir, &replica, &ids).await;
}

#[derive(Default)]
struct Mock {
    objects: Mutex<BTreeMap<String, Bytes>>,
    puts: Mutex<Vec<String>>,
}

/// Path-style S3 that rejects any request whose SigV4 signature, payload
/// hash or signed host does not verify.
async fn mock_s3(
    State(mock): State<Arc<Mock>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let header = |name: &str| headers.get(name).map_or("", |v| v.to_str().unwrap());
    let sha = header("x-amz-content-sha256");
    let expected = sign_v4(
        &Credentials {
            access_key_id: ACCESS,
            secret_access_key: SECRET,
            region: "auto",
            service: "s3",
        },
        method.as_str(),
        uri.path(),
        uri.query().unwrap_or(""),
        &[
            ("host", header("host")),
            ("x-amz-content-sha256", sha),
            ("x-amz-date", header("x-amz-date")),
        ],
        sha,
        header("x-amz-date"),
    );
    if header("authorization") != expected || sha_hex(&body) != sha {
        let error = "<Error><Code>SignatureDoesNotMatch</Code></Error>";
        return (StatusCode::FORBIDDEN, error).into_response();
    }
    let key = uri.path().to_owned();
    if method == Method::PUT {
        mock.puts.lock().unwrap().push(key.clone());
        mock.objects.lock().unwrap().insert(key, body);
        return StatusCode::OK.into_response();
    }
    match mock.objects.lock().unwrap().get(&key) {
        Some(object) => Body::from(object.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn s3_backup_is_incremental_and_restores_an_equivalent_vault() {
    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(Mock::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .fallback(mock_s3)
        .layer(DefaultBodyLimit::disable())
        .with_state(mock.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let json = |secret: &str| {
        serde_json::json!({
            "endpoint": endpoint, "region": "auto", "bucket": "vault-backup",
            "prefix": "site one/", "access_key_id": ACCESS,
            "secret_access_key": secret, "path_style": true,
        })
        .to_string()
    };
    let path = private_file(tmp.path(), "s3.json", &json(SECRET));
    let config = s3::Config::load(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert!(s3::Config::load(&path).is_err(), "group-readable secret");

    let dir = private_dir(tmp.path(), "primary");
    let primary = Running::start(&dir, false).await;
    let (mut ids, etag) = seed(&primary).await;
    primary.stop().await;

    let wrong = private_file(tmp.path(), "wrong.json", &json("not-the-secret"));
    let wrong = s3::Config::load(&wrong).unwrap();
    let refused = s3::backup(&dir, &wrong, false).await.unwrap_err();
    assert!(format!("{refused:#}").contains("SignatureDoesNotMatch"));

    let blobs_put = || {
        let mut puts = mock.puts.lock().unwrap();
        let n = puts.iter().filter(|k| k.contains("/blobs/")).count();
        puts.clear();
        n
    };
    let report = s3::backup(&dir, &config, false).await.unwrap();
    assert_eq!(blobs_put(), 4);
    let first = report
        .split_whitespace()
        .find_map(|w| w.strip_prefix("manifest="))
        .unwrap()
        .to_owned();
    let first_journal = std::fs::read(dir.join("journal")).unwrap();

    // Losing the manifest falls back to HEAD: still nothing to upload.
    mock.objects
        .lock()
        .unwrap()
        .remove("/vault-backup/site%20one/manifests/latest.json")
        .unwrap();
    s3::backup(&dir, &config, false).await.unwrap();
    assert_eq!(blobs_put(), 0);

    // The live background backup uploads only the delta, while serving.
    let primary = Running::start_with(&dir, false, None).await;
    ids.push(primary.put_blob(vec![5; 90_000]).await);
    primary.append(3, &etag).await;
    primary.stop().await;
    let primary = Running::start_with(&dir, false, Some(config.clone())).await;
    let latest = "/vault-backup/site%20one/manifests/latest.json";
    tokio::time::timeout(Duration::from_secs(20), async {
        while !mock.puts.lock().unwrap().iter().any(|k| k == latest) {
            assert_eq!(primary.get("/v1/health").await.0, 200);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    primary.stop().await;
    assert_eq!(blobs_put(), 1);

    let restored = tmp.path().join("restored");
    s3::restore(&restored, &config, None).await.unwrap();
    let mode = std::fs::metadata(&restored).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    assert!(
        s3::restore(&restored, &config, None).await.is_err(),
        "a nonempty destination is never overwritten"
    );
    // An untouched copy of the restored directory passes compare-copy.
    let again = tmp.path().join("again");
    s3::restore(&again, &config, None).await.unwrap();
    ssync_server::compare_copy(&restored, &again).unwrap();
    assert_equivalent(&dir, &restored, &ids).await;

    // A named older manifest restores that point in time.
    let older = tmp.path().join("older");
    s3::restore(&older, &config, Some(&first)).await.unwrap();
    assert_eq!(std::fs::read(older.join("journal")).unwrap(), first_journal);

    // A corrupted object is refused before the directory becomes servable.
    let key = format!(
        "/vault-backup/site%20one/blobs/{}/{}/{}",
        &ids[0][..2],
        &ids[0][2..4],
        ids[0]
    );
    let damaged = Bytes::from(vec![8; 200_000]);
    mock.objects.lock().unwrap().insert(key, damaged);
    let broken = tmp.path().join("broken");
    let refused = s3::restore(&broken, &config, None).await.unwrap_err();
    assert!(format!("{refused:#}").contains("BLAKE3 mismatch"));
    assert!(!broken.join("journal").exists());
}
