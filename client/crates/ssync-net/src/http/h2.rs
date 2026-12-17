//! Multiplexed exchanges share a driver, never a response body or stream cursor.
use super::{Reply, message, protocol};
use crate::{RemoteError, RemoteResult};
use h2::client::SendRequest;
use hyper::{Request, body::Bytes};
use std::{
    future::Future,
    io::{self, Read},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncWrite};

// The caller may itself be inside a runtime. Never block_on that runtime or
// put the connection driver on the thread waiting for its response.
pub(super) fn wait<T: Send + 'static>(
    budget: Duration,
    work: impl Future<Output = io::Result<T>> + Send + 'static,
) -> io::Result<T> {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let rt = RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("HTTP/2 runtime")
    });
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    rt.spawn(async move {
        let _ = tx.send(
            tokio::time::timeout(budget, work)
                .await
                .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into())),
        );
    });
    rx.recv().map_err(io::Error::other)?
}
#[cfg(test)]
mod tests;

mod wire;
use std::sync::atomic::{AtomicBool, Ordering};
pub(super) use wire::TlsGate;
type Opened = (
    h2::client::ResponseFuture,
    h2::SendStream<Bytes>,
    tokio::sync::oneshot::Receiver<()>,
);
struct Open {
    request: Request<()>,
    empty: bool,
    stale: Arc<AtomicBool>,
    reply: tokio::sync::oneshot::Sender<io::Result<Option<Opened>>>,
}
pub(super) struct Session {
    pub(super) registration: std::sync::OnceLock<Arc<std::net::TcpStream>>,
    sender: SendRequest<Bytes>,
    idle: Duration,
    activity: Mutex<Activity>,
    writes: Arc<Mutex<wire::Writes>>,
    open: tokio::sync::mpsc::Sender<Open>,
}
struct Activity {
    since: Option<Duration>,
    unused: bool,
    closed: bool,
}
impl Session {
    pub(super) async fn start<T: AsyncRead + AsyncWrite + Send + Unpin + 'static>(
        io: T,
        idle: Duration,
    ) -> io::Result<Arc<Self>> {
        Self::start_transport(io, idle, None).await
    }
    pub(super) async fn start_transport<T: AsyncRead + AsyncWrite + Send + Unpin + 'static>(
        io: T,
        idle: Duration,
        tls_gate: Option<TlsGate>,
    ) -> io::Result<Arc<Self>> {
        let writes = Arc::new(Mutex::new(wire::Writes::default()));
        let (sender, mut driver) = h2::client::Builder::new()
            .initial_window_size(4 << 20)
            .initial_connection_window_size(16 << 20)
            .initial_max_send_streams(0)
            .enable_push(false)
            .handshake(wire::Wire::new(io, writes.clone(), tls_gate))
            .await
            .map_err(io::Error::other)?;
        let (open, mut requests) = tokio::sync::mpsc::channel::<Open>(32);
        let session = Arc::new(Self {
            registration: Default::default(),
            sender,
            idle,
            activity: Mutex::new(Activity {
                since: super::socket::idle_time(),
                unused: true,
                closed: false,
            }),
            writes: writes.clone(),
            open,
        });
        let weak = Arc::downgrade(&session);
        tokio::spawn(std::future::poll_fn(move |cx| {
            let Some(session) = weak.upgrade() else {
                return std::pin::Pin::new(&mut driver).poll(cx);
            };
            let mut a = session.activity.lock().unwrap();
            // Sample the protocol's open streams, not application handles to buffered replies.
            // Timestamp before the poll that might process END_STREAM, never after it.
            let (active, guarded) = {
                let mut writes = writes.lock().unwrap();
                (writes.active(), writes.guarded())
            };
            if active && !guarded {
                a.since = super::socket::idle_time();
            }
            let result = std::pin::Pin::new(&mut driver).poll(cx);
            a.closed = result.is_ready();
            if !a.closed
                && !writes.lock().unwrap().guarded()
                // h2 retains locally reset IDs to recognize late frames. Those
                // IDs no longer consume a concurrency slot after the wire RST.
                && (writes.lock().unwrap().open_count() < session.sender.current_max_send_streams()
                    || !session.fresh(&a))
                && let std::task::Poll::Ready(Some(open)) = requests.poll_recv(cx)
            {
                if !open.reply.is_closed() {
                    let opened = if session.fresh(&a) {
                        let guard = (!writes.lock().unwrap().active()
                            && !(a.unused && session.idle.is_zero()))
                        .then_some(a.since)
                        .flatten()
                        .map(|since| (since, session.idle));
                        a.unused = false;
                        session
                            .sender
                            .clone()
                            .send_request(open.request, open.empty)
                            .map(|(headers, stream)| {
                                let flushed = writes.lock().unwrap().register(
                                    stream.stream_id().as_u32(),
                                    guard,
                                    open.stale,
                                );
                                Some((headers, stream, flushed))
                            })
                            .map_err(io::Error::other)
                    } else {
                        Ok(None)
                    };
                    let _ = open.reply.send(opened);
                }
                cx.waker().wake_by_ref();
            }
            result
        }));
        Ok(session)
    }
    fn fresh(&self, a: &Activity) -> bool {
        !a.closed
            && (self.writes.lock().unwrap().active()
                || (a.unused && (self.idle.is_zero() || a.since.is_none()))
                || a.since
                    .zip(super::socket::idle_time())
                    .and_then(|(since, now)| now.checked_sub(since))
                    .is_some_and(|age| age < self.idle))
    }
    pub(super) fn usable(&self) -> bool {
        self.fresh(&self.activity.lock().unwrap())
    }
    pub(super) fn exchange(
        self: Arc<Self>,
        req: &Request<&[u8]>,
        timeout: Duration,
        write_timeout: Duration,
        global: Duration,
    ) -> RemoteResult<Option<Reply<'static>>> {
        let head = req.method() == hyper::Method::HEAD;
        let mut request = Request::builder()
            .method(req.method())
            .uri(req.uri())
            .version(hyper::Version::HTTP_2);
        *request.headers_mut().unwrap() = req.headers().clone();
        if matches!(*req.method(), hyper::Method::PUT | hyper::Method::POST) {
            request = request.header("content-length", req.body().len())
        }
        let request = request.body(()).map_err(|_| protocol("invalid request"))?;
        let mut body = Bytes::copy_from_slice(req.body());
        let deadline = Instant::now() + global;
        let stale = Arc::new(AtomicBool::new(false));
        let guard = stale.clone();
        let response = wait(global, async move {
            let (reply, opened) = tokio::sync::oneshot::channel();
            self.open
                .send(Open {
                    request,
                    empty: body.is_empty(),
                    stale: guard,
                    reply,
                })
                .await
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            let Some((mut headers, mut stream, mut flushed)) =
                opened.await.map_err(io::Error::other)??
            else {
                return Ok(None);
            };
            while !body.is_empty() {
                stream.reserve_capacity(body.len().min(16384));
                let capacity = std::future::poll_fn(|cx| stream.poll_capacity(cx));
                let n = tokio::select! {
                    biased;
                    reply = &mut headers => {
                        let reply = reply.map_err(io::Error::other)?;
                        if reply.status().is_success() { return Err(io::ErrorKind::InvalidData.into()); }
                        return Ok(Some(reply));
                    }
                    n = tokio::time::timeout(write_timeout, capacity) => {
                        n.map_err(|_| io::ErrorKind::TimedOut)?.ok_or(io::ErrorKind::BrokenPipe)?.map_err(io::Error::other)?
                    }
                };
                let chunk = body.split_to(body.len().min(n));
                stream
                    .send_data(chunk, body.is_empty())
                    .map_err(io::Error::other)?;
            }
            tokio::select! {
                biased;
                reply = &mut headers => {
                    let reply = reply.map_err(io::Error::other)?;
                    if !reply.status().is_success() {
                        return Ok(Some(reply));
                    }
                    tokio::time::timeout(write_timeout, &mut flushed)
                        .await
                        .map_err(|_| io::ErrorKind::TimedOut)?
                        .map_err(io::Error::other)?;
                    return Ok(Some(reply));
                }
                sent = tokio::time::timeout(write_timeout, &mut flushed) => sent.map_err(|_| io::ErrorKind::TimedOut)?.map_err(io::Error::other)?,
            }
            tokio::time::timeout(timeout, headers)
                .await
                .map_err(|_| io::ErrorKind::TimedOut)?
                .map(Some)
                .map_err(io::Error::other)
        });
        if stale.load(Ordering::Acquire) {
            // The write guard rejected this stream before its first HEADERS byte.
            return Ok(None);
        }
        let response =
            response.map_err(|_| RemoteError::Network("HTTP/2 exchange failed".into()))?;
        let Some(response) = response else {
            return Ok(None);
        };
        let framing = super::validate_reply_framing(&response)?;
        let bodyless = head || matches!(response.status().as_u16(), 204 | 304);
        if !bodyless && framing == message::Framing::Close {
            return Err(protocol("missing HTTP/2 Content-Length"));
        }
        let (parts, body) = response.into_parts();
        Ok(Some(hyper::Response::from_parts(
            parts,
            message::Body::h2(
                Reader {
                    incoming: Some(body),
                    chunk: Bytes::new(),
                    timeout,
                    deadline,
                },
                framing,
                bodyless,
            ),
        )))
    }
}
pub(super) struct Reader {
    incoming: Option<h2::RecvStream>,
    chunk: Bytes,
    timeout: Duration,
    deadline: Instant,
}
impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.chunk.is_empty() {
            let Some(mut stream) = self.incoming.take() else {
                return Ok(0);
            };
            let result = wait(
                self.timeout
                    .min(self.deadline.saturating_duration_since(Instant::now())),
                async move {
                    if let Some(data) = stream.data().await {
                        let data = data.map_err(io::Error::other)?;
                        stream
                            .flow_control()
                            .release_capacity(data.len())
                            .map_err(io::Error::other)?;
                        Ok(Some((stream, data)))
                    } else if stream.trailers().await.map_err(io::Error::other)?.is_some() {
                        Err(io::ErrorKind::InvalidData.into())
                    } else {
                        Ok(None)
                    }
                },
            )?;
            let Some((stream, data)) = result else {
                return Ok(0);
            };
            self.incoming = Some(stream);
            self.chunk = data;
        }
        let n = out.len().min(self.chunk.len());
        out[..n].copy_from_slice(&self.chunk.split_to(n));
        Ok(n)
    }
}
