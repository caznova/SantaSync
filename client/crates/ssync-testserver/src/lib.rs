//! An ephemeral, loopback-only sSync v1 server for tests. No disk persistence.
mod idle;
mod ingress;
mod wire;

use axum::response::Response;
use ssync_net::{MemoryRemote, RecordId};
use std::{
    collections::HashMap,
    io,
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::sync::watch;

/// A valid test credential for [`TestServer::start`]. Never use in a deployment.
pub const TEST_RO_TOKEN: &str = "ssync-in-process-read-only-token-1";
pub const TEST_TOKEN: &str = "ssync-in-process-test-only-token-1";

struct Shared {
    shutdown: watch::Receiver<()>,
    memory: MemoryRemote,
    token_hash: blake3::Hash,
    read_only_token_hash: Option<blake3::Hash>,
    disk_full: AtomicBool,
    labels: Mutex<HashMap<RecordId, String>>,
    /// The next override reply and whether it may only serve a log read.
    override_once: Mutex<Option<(bool, Response)>>,
    accepted: AtomicUsize,
    idle_closes: AtomicUsize,
    disconnect: Mutex<Option<Disconnect>>,
    /// Role refusal for every `PUT /v1/checkpoint`: status and error code.
    checkpoint_put_refusal: Mutex<Option<(u16, &'static str)>>,
}

/// Point at which to cut one request's connection, without an HTTP reply.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Disconnect {
    BeforeDispatch,
    AfterDispatch,
}

/// Owns one HTTP/1.1 listener and its runtime. Drop shuts down the listener and joins the thread.
pub struct TestServer {
    url: String,
    shared: Arc<Shared>,
    shutdown: Option<watch::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    pub fn start() -> io::Result<Self> {
        Self::start_inner(
            TEST_TOKEN,
            MemoryRemote::new(),
            Some(Duration::from_secs(30)),
            None,
            Some(TEST_RO_TOKEN),
        )
    }
    pub fn with_store(token: &str, memory: MemoryRemote) -> io::Result<Self> {
        Self::start_inner(token, memory, Some(Duration::from_secs(30)), None, None)
    }
    /// Isolate client-side pool expiry in transport tests.
    pub fn without_idle_limit() -> io::Result<Self> {
        Self::start_inner(TEST_TOKEN, MemoryRemote::new(), None, None, None)
    }
    pub fn with_idle_limit(limit: Duration) -> io::Result<Self> {
        Self::start_inner(TEST_TOKEN, MemoryRemote::new(), Some(limit), None, None)
    }
    /// Accelerate keep-alive expiry on just the first connection, after its
    /// first reply. Initial requests and all reconnects get the normal budget.
    pub fn with_first_keep_alive_limit(limit: Duration) -> io::Result<Self> {
        Self::start_inner(
            TEST_TOKEN,
            MemoryRemote::new(),
            Some(Duration::from_secs(30)),
            Some(limit),
            None,
        )
    }
    fn start_inner(
        token: &str,
        memory: MemoryRemote,
        idle: Option<Duration>,
        first_keep_alive: Option<Duration>,
        read_only_token: Option<&str>,
    ) -> io::Result<Self> {
        if token.len() < 32
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid test token",
            ));
        }
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let url = format!("http://{}", listener.local_addr()?);
        let (shutdown, rx) = watch::channel(());
        memory.enable_framed_blobs();
        let shared = Arc::new(Shared {
            shutdown: rx,
            memory,
            token_hash: blake3::hash(token.as_bytes()),
            read_only_token_hash: read_only_token.map(|t| blake3::hash(t.as_bytes())),
            disk_full: AtomicBool::default(),
            labels: Mutex::default(),
            override_once: Mutex::default(),
            accepted: AtomicUsize::default(),
            idle_closes: AtomicUsize::default(),
            disconnect: Mutex::default(),
            checkpoint_put_refusal: Mutex::default(),
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let tcp = {
            let _enter = runtime.enter();
            tokio::net::TcpListener::from_std(listener)?
        };
        let state = shared.clone();
        let thread = thread::Builder::new()
            .name("ssync-testserver".into())
            .spawn(move || {
                runtime
                    .block_on(ingress::serve(tcp, state, idle, first_keep_alive))
                    .expect("loopback serve failed");
            })?;
        Ok(Self {
            url,
            shared,
            shutdown: Some(shutdown),
            thread: Some(thread),
        })
    }
    pub fn url(&self) -> &str {
        &self.url
    }
    pub fn store(&self) -> &MemoryRemote {
        &self.shared.memory
    }
    pub fn accepted_connections(&self) -> usize {
        self.shared.accepted.load(Ordering::Relaxed)
    }
    pub fn idle_closes(&self) -> usize {
        self.shared.idle_closes.load(Ordering::Relaxed)
    }
    /// Model the disk floor at write admission, before reading an upload body.
    pub fn set_disk_full(&self, full: bool) {
        self.shared.disk_full.store(full, Ordering::Relaxed);
    }
    pub fn disconnect_once(&self, point: Disconnect) {
        *self.shared.disconnect.lock().unwrap() = Some(point);
    }
    pub fn record_device(&self, id: &RecordId) -> Option<String> {
        self.shared.labels.lock().unwrap().get(id).cloned()
    }
    /// Refuse every `PUT /v1/checkpoint` with this status and error code
    /// after authentication and before the body or slot is examined (§10),
    /// e.g. `(403, "read_only")` or `(404, "not_found")`. Every other route,
    /// the advertised features and the stored slot are untouched. `None`
    /// restores normal publication.
    pub fn refuse_checkpoint_put(&self, refusal: Option<(u16, &'static str)>) {
        *self.shared.checkpoint_put_refusal.lock().unwrap() = refusal;
    }
    /// Replace the next authenticated response, without performing the operation. For malformed-peer tests.
    pub fn reply_once(&self, response: Response) {
        *self.shared.override_once.lock().unwrap() = Some((false, response));
    }
    /// Replace the next log-page read specifically: capability probes between
    /// the header fetch and the first page must not consume the injected body.
    pub fn reply_once_log(&self, response: Response) {
        *self.shared.override_once.lock().unwrap() = Some((true, response));
    }
}
impl Drop for TestServer {
    fn drop(&mut self) {
        drop(self.shutdown.take()); // channel closure wakes every waiter, including late subscribers
        if let Some(t) = self.thread.take()
            && let Err(panic) = t.join()
            && !thread::panicking()
        {
            std::panic::resume_unwind(panic);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssync_net::{HttpRemote, Remote, RemoteError};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn connection_task_panic_reaches_server_owner() {
        let server = TestServer::start().unwrap();
        let client = HttpRemote::new(server.url(), TEST_TOKEN).unwrap();
        // Poison an internal fixture lock so dispatch panics (not a peer error).
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = server.shared.override_once.lock().unwrap();
            panic!("injected fixture fault");
        }));
        assert!(client.stats().is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| drop(server))).is_err());
    }

    /// The managed §11 namespace over the real loopback wire: reserve/stage/
    /// status/admit with the exact replay statuses, the sealed sweep, the
    /// typed absence, and the legacy bare not_found when disabled.
    #[test]
    fn managed_routes_speak_the_v2_namespace() {
        let server = TestServer::start().unwrap();
        server.store().set_managed_enabled(true);
        let client = HttpRemote::new(server.url(), TEST_TOKEN).unwrap();
        let bytes = b"nine byte";
        let target = hex::encode(blake3::hash(bytes).as_bytes());
        let s = client.managed_reserve(&target, 9).unwrap();
        assert_eq!(
            (s.state.as_str(), s.generation, s.length),
            ("reserved", 1, 9)
        );
        assert_eq!(s.lease.state, ssync_net::ManagedLeaseState::Active);
        // Lost-reply replay: 200 with the live reservation's summary.
        let replay = client.managed_reserve(&target, 9).unwrap();
        assert_eq!(
            (replay.id.as_str(), replay.state.as_str()),
            (s.id.as_str(), "reserved")
        );
        let s = client.managed_stage(&s.id, 1, bytes).unwrap();
        assert_eq!((s.state.as_str(), s.generation), ("staged", 2));
        // Length and hash are re-checked; nothing else stages.
        assert_eq!(
            client.managed_stage(&s.id, 2, b"xx"),
            Err(RemoteError::Conflict("length_mismatch".into()))
        );
        let served = client.managed_reservation(&s.id).unwrap();
        assert_eq!(
            (served.id.as_str(), served.state.as_str(), served.generation),
            (s.id.as_str(), "staged", 2)
        );
        let a = client.managed_admit(&s.id, 2).unwrap();
        assert_eq!(
            (a.id.as_str(), a.target.as_str(), a.generation),
            (s.id.as_str(), target.as_str(), 3)
        );
        // The replayed admission answers the recorded outcome.
        let again = client.managed_admit(&s.id, 99).unwrap();
        assert_eq!((again.id, again.generation), (a.id, a.generation));
        assert_eq!(
            server.store().managed_retained_bytes(&target).as_deref(),
            Some(bytes.as_slice())
        );
        // Sealing with nothing eligible answers an empty manifest; the
        // reclaim executes and replays its receipt exactly once per request.
        let m = client.managed_seal_sweep().unwrap();
        assert!(m.entries.is_empty());
        let receipt = client
            .managed_reclaim(&m.manifest, &"d".repeat(64))
            .unwrap();
        assert_eq!(receipt.entries.len(), 0);
        let replayed = client
            .managed_reclaim(&m.manifest, &"d".repeat(64))
            .unwrap();
        assert_eq!(replayed.request, receipt.request);
        // A typed absence under an unknown reservation, not the bare route 404.
        assert!(matches!(
            client.managed_reservation(&"b".repeat(64)),
            Err(RemoteError::Absent(code)) if code == "unknown_reservation"
        ));

        // A disabled fixture is a legacy v1 server: the bare unknown-route
        // refusal for the whole surface.
        let legacy = TestServer::start().unwrap();
        let l = HttpRemote::new(legacy.url(), TEST_TOKEN).unwrap();
        assert_eq!(l.managed_reserve(&target, 9), Err(RemoteError::NotFound));
        assert_eq!(
            l.managed_reservation(&"b".repeat(64)),
            Err(RemoteError::NotFound)
        );
    }
}
