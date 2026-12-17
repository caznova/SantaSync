#![forbid(unsafe_code)]

use std::{net::SocketAddr, path::Path, time::Duration};

use reqwest::{Client, Method, RequestBuilder, Response};
use serde_json::{Value, json};
use ssync_server::{Server, Tokens};
use tokio::{sync::oneshot, task::JoinHandle, time::timeout};

#[path = "cases/audit.rs"]
mod audit;
#[path = "cases/batch.rs"]
mod batch;
#[path = "cases/blob.rs"]
mod blob;
#[path = "cases/journal.rs"]
mod journal;
#[path = "cases/lifecycle.rs"]
mod lifecycle;
#[path = "cases/limits.rs"]
mod limits;
#[path = "cases/live_storage.rs"]
mod live_storage;
#[path = "cases/load.rs"]
mod load;
#[path = "cases/log.rs"]
mod log;
#[path = "cases/ops.rs"]
mod ops;
#[path = "cases/packfile.rs"]
mod packfile;
#[path = "cases/persistence.rs"]
mod persistence;
#[path = "cases/process.rs"]
mod process;
#[path = "cases/review3.rs"]
mod review3;
#[path = "cases/review4.rs"]
mod review4;
#[path = "cases/review5.rs"]
mod review5;
#[path = "cases/review_recovery.rs"]
mod review_recovery;
#[path = "cases/revocation.rs"]
mod revocation;
#[path = "cases/stats.rs"]
mod stats;
#[path = "cases/storage_contract.rs"]
mod storage_contract;
#[path = "cases/vault.rs"]
mod vault;
#[path = "cases/verify.rs"]
mod verify;
#[path = "cases/wave9.rs"]
mod wave9;

const TOKEN: &str = "_in-process-TestBearer_0123456789_-abcdefghijklmnopqrstuvwxyz";
const DEADLINE: Duration = Duration::from_secs(15);

struct Running {
    client: Client,
    addr: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
    /// The named registry when named mode is active; the reload seam used by
    /// SIGHUP in production.
    named: Option<std::sync::Arc<ssync_server::NamedPolicy>>,
}

impl Running {
    async fn start(dir: &Path) -> Self {
        Self::start_policy(dir, Tokens::new([TOKEN]).unwrap().into()).await
    }

    async fn start_policy(dir: &Path, policy: ssync_server::Policy) -> Self {
        Self::start_ops(dir, policy, ssync_server::OpsConfig::default()).await
    }

    async fn start_ops(
        dir: &Path,
        policy: ssync_server::Policy,
        ops: ssync_server::OpsConfig,
    ) -> Self {
        let server = Server::bind_with_ops(
            dir,
            "127.0.0.1:0".parse().unwrap(),
            policy,
            ssync_server::StorageConfig::default(),
            ops,
            |_| Ok(()),
        )
        .await
        .unwrap();
        let named = server.named_policy();
        let addr = server.local_addr().unwrap();
        let (stop, rx) = oneshot::channel();
        let task = tokio::spawn(server.serve(async {
            let _ = rx.await;
        }));
        let client = client();
        Self {
            client,
            addr,
            stop,
            task,
            named,
        }
    }
    async fn stop(self) {
        self.stop.send(()).unwrap();
        drop(self.client);
        timeout(DEADLINE, self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    fn req(&self, method: Method, route: &str) -> RequestBuilder {
        self.client
            .request(method, format!("http://{}/v1/{route}", self.addr))
            .bearer_auth(TOKEN)
    }
    fn get(&self, route: &str) -> RequestBuilder {
        self.req(Method::GET, route)
    }
    fn put(&self, route: &str) -> RequestBuilder {
        self.req(Method::PUT, route)
    }
    fn post(&self, route: &str) -> RequestBuilder {
        self.req(Method::POST, route)
    }
}

async fn wait_for_poll(addr: SocketAddr) {
    let c = client();
    timeout(DEADLINE, async {
        loop {
            let s = json_ok(
                c.get(format!("http://{addr}/v1/stats")).bearer_auth(TOKEN),
                200,
            )
            .await;
            if s["waiting_polls"].as_u64().unwrap() > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

async fn create_header(addr: SocketAddr) {
    send(
        client()
            .put(format!("http://{addr}/v1/vault"))
            .bearer_auth(TOKEN)
            .header("if-none-match", "*")
            .body("wrapped"),
        201,
    )
    .await;
}

fn tempdata() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .http1_only()
        .timeout(DEADLINE)
        .build()
        .unwrap()
}

async fn send(req: RequestBuilder, status: u16) -> Response {
    let r = req.send().await.unwrap();
    assert_eq!(r.status().as_u16(), status, "unexpected response: {r:?}");
    r
}

async fn error(req: RequestBuilder, status: u16, code: &str) -> Value {
    let r = send(req, status).await;
    assert_eq!(r.headers()["content-type"], "application/json");
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"]["code"], code);
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    body
}

async fn json_ok(req: RequestBuilder, status: u16) -> Value {
    let r = send(req, status).await;
    assert_eq!(r.headers()["content-type"], "application/json");
    r.json().await.unwrap()
}

fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

#[tokio::test]
async fn v1_advertises_h2_and_serves_discovery_on_the_same_listener() {
    use http_body_util::{BodyExt, Empty};
    use hyper::{Request, Version, body::Bytes, client::conn::http2};
    use hyper_util::rt::{TokioExecutor, TokioIo};

    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    timeout(DEADLINE, async {
        let tcp = tokio::net::TcpStream::connect(s.addr).await.unwrap();
        let (mut h2, conn) = http2::Builder::new(TokioExecutor::new())
            .handshake(TokioIo::new(tcp))
            .await
            .unwrap();
        let conn = tokio::spawn(conn);
        for route in ["health", "stats"] {
            let h1 = send(s.get(route), 200).await;
            assert_eq!(h1.version(), Version::HTTP_11);
            let h1: Value = h1.json().await.unwrap();
            assert_eq!(h1["protocol"], 1);
            assert_eq!(h1["protocol_revision"], 3);
            let capabilities = h1["capabilities"].as_array().unwrap();
            assert_eq!(capabilities.iter().filter(|cap| *cap == "h2").count(), 1);

            let req = Request::get(format!("http://{}/v1/{route}", s.addr))
                .header("authorization", format!("Bearer {TOKEN}"))
                .body(Empty::<Bytes>::new())
                .unwrap();
            let reply = h2.send_request(req).await.unwrap();
            assert_eq!(reply.version(), Version::HTTP_2);
            assert_eq!(reply.status(), 200);
            let bytes = reply.into_body().collect().await.unwrap().to_bytes();
            let h2_body: Value = serde_json::from_slice(&bytes).unwrap();
            for field in ["protocol", "protocol_revision", "capabilities"] {
                assert_eq!(h2_body[field], h1[field]);
            }
        }
        drop(h2);
        s.stop().await;
        conn.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn health_stats_authentication_and_unknown_routes() {
    let dir = tempfile::tempdir().unwrap();
    let s = Running::start(dir.path()).await;
    let public = |route| s.client.get(format!("http://{}/v1/{route}", s.addr));
    assert_eq!(
        json_ok(public("health"), 200).await,
        json!({"status":"ok","protocol":1,"protocol_revision":3,"capabilities":["batch_blobs","fetch_batch","blob_16m_framed","packfile","h2"]})
    );
    for req in [
        public("stats"),
        public("stats").bearer_auth("incorrect"),
        public("stats").header("authorization", "Basic nonbearer"),
    ] {
        error(req, 401, "unauthorized").await;
    }
    assert_eq!(
        json_ok(s.get("stats"), 200).await,
        json!({"protocol":1,"protocol_revision":3,"capabilities":["batch_blobs","fetch_batch","blob_16m_framed","packfile","h2"],"server_version":env!("CARGO_PKG_VERSION"),"vault_initialized":false,"blob_count":0,"blob_bytes":0,"log_head":0,"log_bytes":0,"waiting_polls":0})
    );
    error(s.get("unknown"), 404, "not_found").await;
    error(s.req(Method::DELETE, "vault"), 404, "not_found").await;
    s.stop().await;
}
