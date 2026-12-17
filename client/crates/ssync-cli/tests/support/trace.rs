//! Loopback recording proxy. A gate holds a selected response *after* the backing store's
//! durable operation and before the importer can advance, independent of scheduler latency.
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    response::Response,
};
use std::{
    mem,
    net::TcpListener,
    process::Child,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};
use tokio::sync::oneshot;

struct Stop {
    method: &'static str,
    prefix: &'static str,
    nth: usize,
    reached: mpsc::Sender<()>,
    resume: oneshot::Receiver<bool>,
}
struct Reject429 {
    method: &'static str,
    prefix: &'static str,
    nth: usize,
    code: &'static str,
    retry_after_s: u64,
    reached: mpsc::Sender<()>,
}
#[derive(Default)]
struct Log {
    requests: Vec<(String, String)>,
    stop: Option<Stop>,
    reject: Option<Reject429>,
}
#[derive(Clone)]
struct Peer {
    base: String,
    agent: ureq::Agent,
    log: Arc<Mutex<Log>>,
}
async fn forward(State(peer): State<Peer>, req: Request) -> Response {
    let (mut parts, body) = req.into_parts();
    let path = parts.uri.path().to_owned();
    let method = parts.method.to_string();
    peer.log
        .lock()
        .unwrap()
        .requests
        .push((method.clone(), parts.uri.to_string()));
    let reject = {
        let mut log = peer.log.lock().unwrap();
        let hit = log
            .reject
            .as_mut()
            .filter(|r| method == r.method && path.starts_with(r.prefix));
        if let Some(r) = hit {
            r.nth -= 1;
            if r.nth == 0 { log.reject.take() } else { None }
        } else {
            None
        }
    };
    if let Some(r) = reject {
        let _ = r.reached.send(());
        let mut builder = Response::builder()
            .status(429)
            .header("retry-after", r.retry_after_s.to_string());
        if method == "HEAD" {
            return builder
                .header("content-length", "0")
                .body(Body::empty())
                .unwrap();
        }
        let payload = format!(
            r#"{{"error":{{"code":"{}","message":"injected"}}}}"#,
            r.code
        );
        builder = builder
            .header("content-type", "application/json")
            .header("content-length", payload.len().to_string());
        return builder.body(Body::from(payload)).unwrap();
    }
    parts.uri = format!("{}{}", peer.base, parts.uri).parse().unwrap();
    let body = to_bytes(body, 32 << 20).await.unwrap();
    let response = tokio::task::spawn_blocking(move || {
        let response = if body.is_empty() {
            peer.agent.run(axum::http::Request::from_parts(parts, ()))
        } else {
            peer.agent
                .run(axum::http::Request::from_parts(parts, body.as_ref()))
        }
        .unwrap();
        let (parts, mut body) = response.into_parts();
        let bytes = body.with_config().limit(32 << 20).read_to_vec().unwrap();
        Response::from_parts(parts, Body::from(bytes))
    })
    .await
    .unwrap();
    let gate = {
        let mut log = peer.log.lock().unwrap();
        let stop = log
            .stop
            .as_mut()
            .filter(|s| method == s.method && path.starts_with(s.prefix));
        if let Some(s) = stop {
            s.nth -= 1;
            if s.nth == 0 { log.stop.take() } else { None }
        } else {
            None
        }
    };
    if let Some(g) = gate {
        let _ = g.reached.send(());
        if g.resume.await == Ok(false) {
            return Response::builder().status(503).body(Body::empty()).unwrap();
        }
    }
    response
}

pub struct Gate(mpsc::Receiver<()>, oneshot::Sender<bool>);
impl Gate {
    pub fn wait(&self, child: &mut Child) {
        loop {
            match self.0.recv_timeout(Duration::from_millis(100)) {
                Ok(()) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => assert!(
                    child.try_wait().unwrap().is_none(),
                    "child exited before selected request"
                ),
                Err(e) => panic!("proxy stopped: {e}"),
            }
        }
    }
    pub fn release(self) {
        let _ = self.1.send(true);
    }
    /// The peer remains reachable, but the successful write acknowledgement does not.
    pub fn lose_ack(self) {
        let _ = self.1.send(false);
    }
}

pub struct Trace {
    pub url: String,
    log: Arc<Mutex<Log>>,
    shutdown: Option<oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Trace {
    pub fn new(base: &str) -> Self {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", tcp.local_addr().unwrap());
        tcp.set_nonblocking(true).unwrap();
        let log = Arc::new(Mutex::new(Log::default()));
        let peer = Peer {
            base: base.to_owned(),
            agent: ureq::Agent::config_builder()
                .http_status_as_error(false)
                .max_redirects(0)
                .proxy(None)
                .build()
                .into(),
            log: log.clone(),
        };
        let (shutdown, rx) = oneshot::channel();
        let worker = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async move {
                let tcp = tokio::net::TcpListener::from_std(tcp).unwrap();
                let app = Router::new().fallback(forward).with_state(peer);
                tokio::select! { result = axum::serve(tcp,app).into_future() => result.unwrap(), _ = rx => () }
            });
        });
        Self {
            url,
            log,
            shutdown: Some(shutdown),
            worker: Some(worker),
        }
    }
    pub fn gate(&self, method: &'static str, prefix: &'static str, nth: usize) -> Gate {
        let (reached, rx) = mpsc::channel();
        let (tx, resume) = oneshot::channel();
        assert!(
            self.log
                .lock()
                .unwrap()
                .stop
                .replace(Stop {
                    method,
                    prefix,
                    nth,
                    reached,
                    resume
                })
                .is_none()
        );
        Gate(rx, tx)
    }
    pub fn reject_429(
        &self,
        method: &'static str,
        prefix: &'static str,
        nth: usize,
        code: &'static str,
        retry_after_s: u64,
    ) -> mpsc::Receiver<()> {
        let (reached, rx) = mpsc::channel();
        assert!(
            self.log
                .lock()
                .unwrap()
                .reject
                .replace(Reject429 {
                    method,
                    prefix,
                    nth,
                    code,
                    retry_after_s,
                    reached,
                })
                .is_none()
        );
        rx
    }
    pub fn drain(&self) -> Vec<(String, String)> {
        mem::take(&mut self.log.lock().unwrap().requests)
    }
}
impl Drop for Trace {
    fn drop(&mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        self.worker.take().unwrap().join().unwrap();
    }
}
