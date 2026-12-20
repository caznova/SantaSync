//! The plaintext listener. A connection is HTTP/1.1, or HTTP/2 with prior
//! knowledge (h2c) when the client opens with the HTTP/2 preface. There is no
//! HTTP/1 Upgrade and no TLS here. Any TLS and ALPN (including `h2`) belong
//! at an external terminator, which can forward over HTTP/1.1 or h2c.
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::{Router, body::Bytes};
use futures_util::{StreamExt, TryStreamExt, task::AtomicWaker};
use hyper::{
    Version,
    body::Body as _,
    header::{CONNECTION, HeaderValue},
    service::{Service, service_fn},
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto,
    service::TowerToHyperService,
};
use socket2::SockRef;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::{Instant, Sleep, sleep, sleep_until, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

const IDLE: Duration = Duration::from_secs(30);
/// Largest HTTP/1 read buffer per connection: request head plus buffered body bytes.
const HTTP1_READ_BUFFER: usize = 256 << 10;
/// Hyper doubles its adaptive read size after a full read. Limit H1 reads
/// so a large head can use the full buffer but streaming bodies retain the
/// old 32 KiB adaptive read size ceiling.
const HTTP1_READ_CHUNK: u64 = 16 << 10;
type Deadline = Option<Pin<Box<Sleep>>>;
/// HTTP/2 receive windows, per stream and per connection. Like the socket
/// buffers and `HTTP1_READ_BUFFER` on HTTP/1, they bound the request bytes a
/// connection may hold unread while a handler is slower than its client.
const H2_STREAM_WINDOW: u32 = 4 << 20;
const H2_CONNECTION_WINDOW: u32 = 16 << 20;
const H2_MAX_FRAME: u32 = 16 << 10;
/// HTTP/2 streams open at once per connection (hyper's default is 200). The
/// admission semaphore, not this number, keeps the open-file budget: every
/// admitted request costs a permit wherever it runs.
const H2_MAX_STREAMS: u32 = 32;
/// Keep the baseline 1 MiB per-connection pre-accept reservation for HTTP/1.
/// Detected h2c connections separately reserve their exact 16 MiB receive
/// window before Hyper starts receiving or admitting streams.
const TRANSPORT_BYTES: usize = 64 << 20;
const TRANSPORT_RESERVATION: u32 = 1 << 20;
const H2_EXTRA_RESERVATION: u32 = H2_CONNECTION_WINDOW - TRANSPORT_RESERVATION;
const H1_HEADROOM_BYTES: usize = 16 << 20;
/// Intentional 45 MiB H2 top-up cap (at most three fully reserved 16 MiB H2
/// connections under the 64 MiB shared transport budget with 16 MiB H1
/// headroom). A fourth concurrent H2 connection waits and closes at the 30 s
/// `IDLE` deadline if credit does not become available. Revisit if expected
/// concurrent H2 connections exceed three (pending contract-owner sign-off).
const H2_BUDGET_BYTES: usize = 3 * H2_EXTRA_RESERVATION as usize;
const _: () = {
    assert!(TRANSPORT_RESERVATION as usize >= HTTP1_READ_BUFFER);
    assert!(TRANSPORT_RESERVATION as usize <= TRANSPORT_BYTES);
    assert!(H2_CONNECTION_WINDOW <= TRANSPORT_BYTES as u32);
    assert!(H1_HEADROOM_BYTES >= TRANSPORT_RESERVATION as usize);
    assert!(
        H2_BUDGET_BYTES + 3 * TRANSPORT_RESERVATION as usize + H1_HEADROOM_BYTES <= TRANSPORT_BYTES
    );
};
struct TransportLease {
    permits: Mutex<Vec<OwnedSemaphorePermit>>,
    released: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    credit_wait_pending: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}
impl Drop for TransportLease {
    fn drop(&mut self) {
        self.permits
            .get_mut()
            .expect("transport lease poisoned")
            .clear();
        if let Some(released) = &self.released {
            released.notify_waiters();
        }
    }
}
type SharedTransportLease = Arc<TransportLease>;
/// Maximum raw bytes discarded after an early HTTP/1 refusal. This is a
/// connection-teardown bound, not a request-body limit: ordinary admitted
/// requests still use each endpoint's full size limit.
const REJECT_DRAIN_BUDGET: u64 = 16 << 20;

/// What a connection is waiting for. HTTP/1 never polls the socket for input
/// while a handler runs (`half_close` disables hyper's speculative EOF probes),
/// so a long poll or a slow download never counts as waiting for request
/// bytes. An HTTP/2 connection always polls for frames, so the service layer
/// reports the same facts here: a connection whose in-flight requests have all
/// received their bodies, or that is only holding requests waiting for
/// admission, is busy rather than waiting.
struct Activity {
    http2: AtomicBool,
    /// Requests waiting for admission, in a handler, or still responding.
    active: AtomicUsize,
    /// Admitted requests whose body has not completed.
    receiving: AtomicUsize,
    /// HTTP/2 response bodies that still need to be polled for data.
    sending: AtomicUsize,
    /// Advances when an HTTP/2 response body makes progress.
    sent: AtomicU64,
    /// Request heads completed so far: the count changes when the wait for
    /// a head ends, so the next wait starts a fresh header budget.
    heads: AtomicU64,
    /// Wakes the connection's read whenever a count changes.
    changed: AtomicWaker,
}

impl Activity {
    fn new() -> Self {
        Self {
            http2: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            receiving: AtomicUsize::new(0),
            sending: AtomicUsize::new(0),
            sent: AtomicU64::new(0),
            heads: AtomicU64::new(0),
            changed: AtomicWaker::new(),
        }
    }

    /// True while a read must be timed: a body is being received, or nothing
    /// has been accepted yet on this connection.
    fn waiting_for_input(&self) -> bool {
        self.receiving.load(Ordering::Acquire) > 0 || self.waiting_for_head()
    }

    /// True while no request is in flight: the next head may be trickled.
    fn waiting_for_head(&self) -> bool {
        self.active.load(Ordering::Acquire) == 0
    }

    fn head_completed(&self) {
        self.heads.fetch_add(1, Ordering::AcqRel);
        self.changed.wake();
    }
}

/// One count of an [`Activity`], released exactly once when dropped.
struct Counted(Arc<Activity>, fn(&Activity) -> &AtomicUsize);

impl Counted {
    fn new(activity: &Arc<Activity>, counter: fn(&Activity) -> &AtomicUsize) -> Self {
        counter(activity).fetch_add(1, Ordering::AcqRel);
        activity.changed.wake();
        Self(activity.clone(), counter)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        (self.1)(&self.0).fetch_sub(1, Ordering::AcqRel);
        self.0.changed.wake();
    }
}

const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Replays the bounded bytes consumed by protocol detection before delegating
/// socket IO to Hyper. The detector never consumes unbounded request data.
struct PrefixedIo<S> {
    stream: S,
    prefix: [u8; H2_PREFACE.len()],
    position: usize,
    length: usize,
}

impl<S> PrefixedIo<S> {
    fn new(stream: S, prefix: [u8; H2_PREFACE.len()], length: usize) -> Self {
        Self {
            stream,
            prefix,
            position: 0,
            length,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedIo<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.position < this.length {
            let n = buf.remaining().min(this.length - this.position);
            buf.put_slice(&this.prefix[this.position..this.position + n]);
            this.position += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, bytes)
    }
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write_vectored(cx, bytes)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

/// Constant-space wire progress observer, not a second HTTP parser. Hyper
/// still validates all framing/HPACK. Observe from byte zero (including auto
/// detection's read-ahead), so service activity cannot hide partial frames or
/// an unfinished HEADERS/CONTINUATION block. No payload is retained here.
#[derive(Default)]
struct H2Progress {
    preface: usize,
    http1: bool,
    header: [u8; 9],
    used: usize,
    remaining: usize,
    frame_timer: Deadline,
    headers_timer: Deadline,
}

impl H2Progress {
    fn observe(&mut self, mut bytes: &[u8]) {
        if self.http1 {
            return;
        }
        while !bytes.is_empty() {
            if self.preface < H2_PREFACE.len() {
                if bytes[0] != H2_PREFACE[self.preface] {
                    self.http1 = true;
                    return;
                }
                self.preface += 1;
                bytes = &bytes[1..];
                continue;
            }
            if self.used < 9 {
                if self.used == 0 {
                    self.frame_timer = Some(Box::pin(sleep(IDLE)));
                }
                let n = (9 - self.used).min(bytes.len());
                self.header[self.used..self.used + n].copy_from_slice(&bytes[..n]);
                self.used += n;
                bytes = &bytes[n..];
                if self.used < 9 {
                    continue;
                }
                self.remaining = (usize::from(self.header[0]) << 16)
                    | (usize::from(self.header[1]) << 8)
                    | usize::from(self.header[2]);
                if self.header[3] == 1 && self.headers_timer.is_none() {
                    // Include time spent receiving this frame's nine-byte header.
                    self.headers_timer = Some(Box::pin(tokio::time::sleep_until(
                        self.frame_timer.as_ref().unwrap().deadline(),
                    )));
                }
            }
            let n = self.remaining.min(bytes.len());
            self.remaining -= n;
            bytes = &bytes[n..];
            if self.remaining == 0 {
                if matches!(self.header[3], 1 | 9) && self.header[4] & 4 != 0 {
                    self.headers_timer = None;
                }
                self.used = 0;
                self.frame_timer = None;
            }
        }
    }

    fn expired(&mut self, cx: &mut Context<'_>) -> bool {
        // Poll both so both deadlines register a wakeup. Unlike `expired`,
        // absence here means no partial wire unit, not the start of a wait.
        let frame = self
            .frame_timer
            .as_mut()
            .is_some_and(|t| t.as_mut().poll(cx).is_ready());
        let headers = self
            .headers_timer
            .as_mut()
            .is_some_and(|t| t.as_mut().poll(cx).is_ready());
        frame || headers
    }
}

struct ReadIdle<S> {
    stream: S,
    _lease: SharedTransportLease,
    progress: H2Progress,
    timer: Deadline,
    write_timer: Deadline,
    send_timer: Deadline,
    send_phase: u64,
    activity: Arc<Activity>,
    /// Absolute deadline of the head being waited for, and the `heads` count
    /// at the start of that wait (accept, or the end of the previous response).
    head_timer: Deadline,
    head_phase: u64,
    accepted_at: Instant,
    /// Set by the service once an HTTP/1 reply went out before its body was read.
    rejected: Arc<AtomicBool>,
    stop: CancellationToken,
    /// Bytes left to discard after a rejected request, with their inactivity timer.
    drain: Option<(u64, Deadline)>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for ReadIdle<S> {
    // Time actual waits for input, not total elapsed header/body transfer time.
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.activity.changed.register(cx.waker());
        // HTTP/2 can stop polling a response body for lack of flow-control
        // credit, even though no socket write is blocked. Bound that wait
        // without timing handlers that have not produced a response yet.
        if this.activity.sending.load(Ordering::Acquire) > 0 {
            let phase = this.activity.sent.load(Ordering::Acquire);
            if phase != this.send_phase {
                this.send_phase = phase;
                this.send_timer = None;
            }
            if expired(&mut this.send_timer, cx) {
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
        } else {
            this.send_timer = None;
        }
        // Two deadlines while waiting for a head: 30 seconds without any
        // byte, and 30 seconds from the start of the wait however slowly the
        // head trickles in. Hyper's own header timeout only starts once it
        // has seen the first bytes, after version detection.
        if this.activity.waiting_for_head() {
            let phase = this.activity.heads.load(Ordering::Acquire);
            if phase != this.head_phase {
                this.head_phase = phase;
                let deadline = if phase == 0 {
                    this.accepted_at + IDLE
                } else {
                    Instant::now() + IDLE
                };
                this.head_timer = Some(Box::pin(sleep_until(deadline)));
                this.timer = None;
            }
            if expired(&mut this.head_timer, cx) {
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
        } else {
            this.head_timer = None;
        }
        if this.progress.expired(cx) {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        let before = buf.filled().len();
        let result = if this.activity.http2.load(Ordering::Relaxed) {
            Pin::new(&mut this.stream).poll_read(cx, buf)
        } else {
            Pin::new(&mut (&mut this.stream).take(HTTP1_READ_CHUNK)).poll_read(cx, buf)
        };
        if let Poll::Ready(result) = result {
            this.progress.observe(&buf.filled()[before..]);
            // Register freshly started deadlines even if Hyper does not
            // immediately poll this IO again.
            let _ = this.progress.expired(cx);
            this.timer = None;
            return Poll::Ready(result);
        }
        if !this.activity.waiting_for_input() {
            this.timer = None;
        } else if expired(&mut this.timer, cx) {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        Poll::Pending
    }
}

fn expired(timer: &mut Deadline, cx: &mut Context<'_>) -> bool {
    timer
        .get_or_insert_with(|| Box::pin(sleep(IDLE)))
        .as_mut()
        .poll(cx)
        .is_ready()
}

fn write_progress(
    timer: &mut Deadline,
    cx: &mut Context<'_>,
    result: Poll<io::Result<usize>>,
) -> Poll<io::Result<usize>> {
    if result.is_ready() {
        *timer = None;
        return result;
    }
    if expired(timer, cx) {
        return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
    }
    Poll::Pending
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for ReadIdle<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.stream).poll_write(cx, bytes);
        write_progress(&mut this.write_timer, cx, result)
    }
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.stream).poll_write_vectored(cx, bytes);
        write_progress(&mut this.write_timer, cx, result)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(Pin::new(&mut this.stream).poll_shutdown(cx))?;
        if !this.rejected.load(Ordering::Acquire) {
            return Poll::Ready(Ok(()));
        }
        // RFC 9112 section 9.6: don't let a TCP reset from unread incoming
        // data erase an early final response. Hyper has flushed the 413 and
        // half-closed the write side. Briefly discard raw bytes, not HTTP
        // messages; no parser, file, body buffer or storage worker is
        // involved. HTTP/2 never lands here: hyper resets that stream itself.
        let (left, timer) = this.drain.get_or_insert((REJECT_DRAIN_BUDGET, None));
        let mut buf = [0u8; 8192];
        loop {
            if *left == 0 || this.stop.is_cancelled() {
                break;
            }
            let len = (*left).min(buf.len() as u64) as usize;
            let mut read = ReadBuf::new(&mut buf[..len]);
            match Pin::new(&mut this.stream).poll_read(cx, &mut read) {
                Poll::Ready(Ok(())) => match read.filled().len() {
                    0 => break, // EOF
                    n => {
                        *left -= n as u64;
                        *timer = None;
                    }
                },
                Poll::Ready(Err(_)) => break,
                Poll::Pending => {
                    // Use the normal read-inactivity timer, NOT a total deadline.
                    if expired(timer, cx) {
                        break;
                    }
                    return Poll::Pending;
                }
            }
        }
        Poll::Ready(Ok(()))
    }
}

/// Socket options of every accepted connection. TCP keepalive detects a dead
/// peer; TCP_NODELAY sends the first bytes of a reply at once instead of
/// holding them behind Nagle's algorithm for an acknowledgement that a
/// request-response peer has no reason to send yet.
fn configure(stream: &TcpStream) -> io::Result<()> {
    SockRef::from(stream).set_keepalive(true)?;
    stream.set_nodelay(true)
}

fn auto_config() -> auto::Builder<TokioExecutor> {
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .half_close(true)
        .timer(hyper_util::rt::TokioTimer::new())
        // Second line behind `ReadIdle`'s absolute header deadline, which
        // starts at accept / the end of the previous response while this one
        // starts at the head's first byte.
        .header_read_timeout(IDLE)
        .max_buf_size(HTTP1_READ_BUFFER);
    builder
        .http2()
        .initial_stream_window_size(H2_STREAM_WINDOW)
        .initial_connection_window_size(H2_CONNECTION_WINDOW)
        .adaptive_window(false)
        .max_frame_size(H2_MAX_FRAME)
        .max_concurrent_streams(H2_MAX_STREAMS);
    builder
}

/// The response body holding the request's `active` count until hyper drops
/// it: sent to the end, reset, or abandoned with the connection.
struct InFlight {
    body: axum::body::Body,
    _active: Counted,
    _permit: OwnedSemaphorePermit,
    _lease: SharedTransportLease,
    sending: Option<Counted>,
}

impl http_body::Body for InFlight {
    type Data = Bytes;
    type Error = <axum::body::Body as http_body::Body>::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        let frame = Pin::new(&mut self.body).poll_frame(cx);
        if frame.is_ready()
            && let Some(Counted(activity, _)) = &self.sending
        {
            activity.sent.fetch_add(1, Ordering::AcqRel);
            activity.changed.wake();
        }
        frame
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

type Reply = hyper::Response<InFlight>;
type Boxed = Pin<Box<dyn Future<Output = Result<Reply, std::convert::Infallible>> + Send>>;

/// One request. Admission is one permit per request in flight across the
/// server, so HTTP/2 streams cost what HTTP/1 connections cost and the
/// connection limit doubles as the limit on concurrently open spool and blob
/// files. The permit lasts through response streaming, not just until the
/// handler returns headers.
async fn handle(
    req: hyper::Request<hyper::body::Incoming>,
    router: TowerToHyperService<Router>,
    activity: Arc<Activity>,
    admission: Arc<Semaphore>,
    lease: SharedTransportLease,
    rejected: Arc<AtomicBool>,
    close_conn: CancellationToken,
) -> Result<Reply, std::convert::Infallible> {
    let (parts, body) = req.into_parts();
    let http1 = matches!(parts.version, Version::HTTP_10 | Version::HTTP_11);
    if !http1 {
        activity.http2.store(true, Ordering::Relaxed);
    }
    let length = body.size_hint().exact();
    let received = Arc::new(AtomicU64::new(0));
    let count = received.clone();
    // Waiting for admission holds no file, lock or request permit. Its
    // connection already owns transport credit. The head is complete: the
    // header budget of this wait is over.
    let active = Counted::new(&activity, |a| &a.active);
    activity.head_completed();
    let permit = admission
        .acquire_owned()
        .await
        .expect("admission semaphore is never closed");
    // Ends when the body ends, errors or is dropped unread.
    let mut receiving = (!body.is_end_stream()).then(|| Counted::new(&activity, |a| &a.receiving));
    let body_lease = lease.clone();
    let end = futures_util::stream::poll_fn(move |_| {
        // Keep the lease even if a handler transfers its body to another task.
        let _ = &body_lease;
        // Polled once the body is at its end; dropped unread with the stream.
        drop(receiving.take());
        Poll::Ready(None)
    });
    let stream = axum::body::Body::new(body)
        .into_data_stream()
        .inspect_ok(move |bytes| {
            count.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        })
        .chain(end);
    let req = hyper::Request::from_parts(parts, axum::body::Body::from_stream(stream));
    let mut response = router.call(req).await?;
    let mismatch = length != Some(received.load(Ordering::Relaxed));
    // HTTP/1 closes after a reply the client cannot recover from on the same
    // connection; HTTP/2 forbids connection headers and resets its own streams.
    if http1 && (mismatch || matches!(response.status().as_u16(), 400 | 411 | 413)) {
        rejected.store(true, Ordering::Release);
        response
            .headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
    } else if !http1
        && response
            .headers()
            .get(CONNECTION)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"close"))
    {
        // Honor contract-stated connection close (e.g. 429-close, 429 upload_busy, 408)
        // on HTTP/2 by initiating graceful shutdown (GOAWAY).
        close_conn.cancel();
    }
    let (parts, body) = response.into_parts();
    let sending =
        (!http1 && !body.is_end_stream()).then(|| Counted::new(&activity, |a| &a.sending));
    Ok(hyper::Response::from_parts(
        parts,
        InFlight {
            body,
            _active: active,
            _permit: permit,
            _lease: lease,
            sending,
        },
    ))
}

fn connection_service(
    router: Router,
    activity: Arc<Activity>,
    admission: Arc<Semaphore>,
    lease: SharedTransportLease,
    rejected: Arc<AtomicBool>,
    close_conn: CancellationToken,
) -> impl Service<
    hyper::Request<hyper::body::Incoming>,
    Response = Reply,
    Error = std::convert::Infallible,
    Future = Boxed,
> {
    let router = TowerToHyperService::new(router);
    service_fn(move |req| -> Boxed {
        Box::pin(handle(
            req,
            router.clone(),
            activity.clone(),
            admission.clone(),
            lease.clone(),
            rejected.clone(),
            close_conn.clone(),
        ))
    })
}

/// One configured connection: version detection, both protocols, the idle
/// rules and the post-rejection drain. The IO is owned by hyper once served.
async fn driven_with_lease<S>(
    io: S,
    router: Router,
    admission: Arc<Semaphore>,
    lease: SharedTransportLease,
    stop: CancellationToken,
    accepted_at: Instant,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: AsyncRead + AsyncWrite + Unpin + 'static,
{
    let activity = Arc::new(Activity::new());
    let rejected = Arc::new(AtomicBool::new(false));
    let close_conn = CancellationToken::new();
    let svc = connection_service(
        router,
        activity.clone(),
        admission,
        lease.clone(),
        rejected.clone(),
        close_conn.clone(),
    );
    let io = ReadIdle {
        stream: io,
        _lease: lease,
        accepted_at,
        progress: H2Progress::default(),
        timer: None,
        write_timer: None,
        send_timer: None,
        send_phase: 0,
        head_timer: Some(Box::pin(sleep_until(accepted_at + IDLE))),
        head_phase: 0,
        activity,
        rejected,
        stop: stop.clone(),
        drain: None,
    };
    let builder = auto_config();
    let conn = builder.serve_connection(TokioIo::new(io), svc);
    tokio::pin!(conn);
    tokio::select! {
        result = &mut conn => result,
        _ = stop.cancelled() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
            Ok(())
        }
        _ = close_conn.cancelled() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
            Ok(())
        }
    }
}

#[cfg(test)]
async fn driven<S>(
    io: S,
    router: Router,
    admission: Arc<Semaphore>,
    stop: CancellationToken,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: AsyncRead + AsyncWrite + Unpin + 'static,
{
    let accepted_at = Instant::now();
    let lease = reserve_transport(Arc::new(Semaphore::new(TRANSPORT_BYTES)), None).await;
    driven_with_lease(io, router, admission, lease, stop, accepted_at).await
}

#[allow(clippy::too_many_arguments)]
async fn connection<S>(
    mut stream: S,
    router: Router,
    admission: Arc<Semaphore>,
    lease: SharedTransportLease,
    transport: Arc<Semaphore>,
    h2_budget: Arc<Semaphore>,
    released: Arc<tokio::sync::Notify>,
    stop: CancellationToken,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let accepted_at = Instant::now();
    let deadline = accepted_at + IDLE;
    let mut preface = [0u8; H2_PREFACE.len()];
    let mut used = 0;
    let is_h2 = loop {
        if used == preface.len() {
            break true;
        }
        let count = tokio::select! {
            _ = stop.cancelled() => return,
            res = timeout_at(deadline, stream.read(&mut preface[used..])) => match res {
                Ok(Ok(count)) => count,
                _ => return,
            }
        };
        if count == 0 {
            return;
        }
        used += count;
        if preface[..used] != H2_PREFACE[..used] {
            break false;
        }
    };
    if is_h2 {
        #[cfg(test)]
        let credit_wait_fut = with_pending_probe(
            timeout_at(deadline, reserve_h2_window(transport, h2_budget, released)),
            lease
                .credit_wait_pending
                .lock()
                .expect("transport lease poisoned")
                .take(),
        );
        #[cfg(not(test))]
        let credit_wait_fut =
            timeout_at(deadline, reserve_h2_window(transport, h2_budget, released));
        let (h2_permit, transport_permit) = tokio::select! {
            _ = stop.cancelled() => return,
            res = credit_wait_fut => match res {
                Ok(permits) => permits,
                Err(_) => {
                    record_h2_credit_timeout();
                    return;
                }
            }
        };
        let mut permits = lease.permits.lock().expect("transport lease poisoned");
        permits.push(h2_permit);
        permits.push(transport_permit);
    }
    let io = PrefixedIo::new(stream, preface, used);
    let _ = driven_with_lease(io, router, admission, lease, stop, accepted_at).await;
}

async fn reserve_transport(
    budget: Arc<Semaphore>,
    released: Option<Arc<tokio::sync::Notify>>,
) -> SharedTransportLease {
    Arc::new(TransportLease {
        permits: Mutex::new(vec![
            budget
                .acquire_many_owned(TRANSPORT_RESERVATION)
                .await
                .expect("transport semaphore is never closed"),
        ]),
        released,
        #[cfg(test)]
        credit_wait_pending: Mutex::new(None),
    })
}

static H2_CREDIT_TIMEOUTS: AtomicU64 = AtomicU64::new(0);

fn record_h2_credit_timeout() {
    let total = H2_CREDIT_TIMEOUTS.fetch_add(1, Ordering::Relaxed) + 1;
    // Bound stderr output under sustained H2 credit exhaustion (O(log N) lines),
    // and keep the message free of peer addresses, headers, or other request data.
    if total.is_power_of_two() {
        eprintln!(
            "ssync-server: h2 pre-admission credit wait timed out after {}s (total={total})",
            IDLE.as_secs()
        );
    }
}

#[cfg(test)]
fn h2_credit_timeouts() -> u64 {
    H2_CREDIT_TIMEOUTS.load(Ordering::Relaxed)
}

#[cfg(test)]
async fn with_pending_probe<F: std::future::Future>(
    fut: F,
    mut probe: Option<tokio::sync::oneshot::Sender<()>>,
) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    std::future::poll_fn(|cx| {
        let poll = fut.as_mut().poll(cx);
        if poll.is_pending()
            && let Some(tx) = probe.take()
        {
            let _ = tx.send(());
        }
        poll
    })
    .await
}

async fn reserve_h2_window(
    transport: Arc<Semaphore>,
    h2_budget: Arc<Semaphore>,
    released: Arc<tokio::sync::Notify>,
) -> (OwnedSemaphorePermit, OwnedSemaphorePermit) {
    let h2_permit = h2_budget
        .acquire_many_owned(H2_EXTRA_RESERVATION)
        .await
        .expect("HTTP/2 transport semaphore is never closed");
    loop {
        let notified = released.notified();
        if let Ok(transport_permit) = transport
            .clone()
            .try_acquire_many_owned(H2_EXTRA_RESERVATION)
        {
            return (h2_permit, transport_permit);
        }
        notified.await;
    }
}

pub(super) fn connection_limit() -> io::Result<usize> {
    use rustix::process::{Resource, getrlimit};
    // One socket plus one spool/blob per connection. Leave additional room
    // for the journal, LOCK, the runtime, publishing, and directory fences.
    // An HTTP/2 stream holding a spool or blob file takes an admission permit
    // under the same limit, so multiplexing does not multiply that budget.
    let soft = getrlimit(Resource::Nofile).current.unwrap_or(u64::MAX);
    let cap = soft.saturating_sub(32) / 2;
    if cap == 0 {
        return Err(io::Error::other(
            "open-file limit too small to serve connections",
        ));
    }
    Ok(cap.min(4096) as usize)
}

#[cfg(test)]
pub(super) async fn serve(
    listener: TcpListener,
    limit: usize,
    router: Router,
    stopping: CancellationToken,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    serve_with_tls(listener, None, limit, router, stopping, shutdown).await
}

pub(super) async fn serve_with_tls(
    listener: TcpListener,
    tls: Option<tokio_rustls::TlsAcceptor>,
    limit: usize,
    router: Router,
    stopping: CancellationToken,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let transport = Arc::new(Semaphore::new(TRANSPORT_BYTES));
    let h2_budget = Arc::new(Semaphore::new(H2_BUDGET_BYTES));
    let released = Arc::new(tokio::sync::Notify::new());
    serve_with_budget_and_tls(
        move |cx| listener.poll_accept(cx).map_ok(|(stream, _)| stream),
        tls,
        limit,
        router,
        stopping,
        shutdown,
        transport,
        h2_budget,
        released,
    )
    .await
}

/// The production accept loop, with poll-based acceptance and a budget supplied
/// explicitly so ordering/cancellation can be tested without connection load.
/// `accept` owns the listener; it must not be polled until credit is reserved.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn serve_with_budget(
    accept: impl FnMut(&mut Context<'_>) -> Poll<io::Result<TcpStream>>,
    limit: usize,
    router: Router,
    stopping: CancellationToken,
    shutdown: impl Future<Output = ()>,
    transport: Arc<Semaphore>,
    h2_budget: Arc<Semaphore>,
    released: Arc<tokio::sync::Notify>,
) -> io::Result<()> {
    serve_with_budget_and_tls(
        accept, None, limit, router, stopping, shutdown, transport, h2_budget, released,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_with_budget_and_tls(
    mut accept: impl FnMut(&mut Context<'_>) -> Poll<io::Result<TcpStream>>,
    tls: Option<tokio_rustls::TlsAcceptor>,
    limit: usize,
    router: Router,
    stopping: CancellationToken,
    shutdown: impl Future<Output = ()>,
    transport: Arc<Semaphore>,
    h2_budget: Arc<Semaphore>,
    released: Arc<tokio::sync::Notify>,
) -> io::Result<()> {
    let admission = Arc::new(Semaphore::new(limit));
    let mut tasks = JoinSet::new();
    tokio::pin!(shutdown);
    let result = loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break Ok(()),
            Some(_) = tasks.join_next(), if !tasks.is_empty() => (),
            incoming = async {
                let lease = reserve_transport(transport.clone(), Some(released.clone())).await;
                std::future::poll_fn(&mut accept).await.map(|stream| (stream, lease))
            }, if tasks.len() < limit => {
                let (stream, lease) = match incoming {
                    Ok(pair) => pair,
                    Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted) => continue,
                    // Do not spin or exit the server on temporary resource exhaustion.
                    Err(_) => { tokio::select! { _ = sleep(Duration::from_secs(1)) => continue, _ = &mut shutdown => break Ok(()) } }
                };
                if let Err(e) = configure(&stream) { break Err(e); }
                if let Some(acceptor) = tls.clone() {
                    let router = router.clone();
                    let admission = admission.clone();
                    let transport = transport.clone();
                    let h2_budget = h2_budget.clone();
                    let released = released.clone();
                    let stopping = stopping.clone();
                    tasks.spawn(async move {
                        let deadline = Instant::now() + IDLE;
                        let tls_stream = tokio::select! {
                            _ = stopping.cancelled() => return,
                            res = timeout_at(deadline, acceptor.accept(stream)) => match res {
                                Ok(Ok(s)) => s,
                                _ => return,
                            }
                        };
                        connection(
                            tls_stream,
                            router,
                            admission,
                            lease,
                            transport,
                            h2_budget,
                            released,
                            stopping,
                        )
                        .await;
                    });
                } else {
                    tasks.spawn(connection(
                        stream,
                        router.clone(),
                        admission.clone(),
                        lease,
                        transport.clone(),
                        h2_budget.clone(),
                        released.clone(),
                        stopping.clone(),
                    ));
                }
            }
        }
    };
    drop(accept);
    stopping.cancel();
    if timeout(Duration::from_secs(30), async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tasks.shutdown().await;
    }
    result
}

#[cfg(test)]
mod q1_framing;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::Bytes,
        http::StatusCode,
        routing::{get, post},
    };
    use futures_util::{future, stream};
    use http_body_util::{BodyExt, Full};
    use hyper::client::conn::http2;
    use std::convert::Infallible;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
        net::TcpListener,
        task::JoinHandle,
    };

    const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    type Outcome = Result<(), Box<dyn std::error::Error + Send + Sync>>;
    type Stalled = http_body_util::combinators::UnsyncBoxBody<Bytes, axum::Error>;

    /// A server connection over an in-memory pipe, served in the background
    /// and already polled once, so that its clocks start at "accept" rather
    /// than at the test's first time advance.
    async fn start(router: Router, permits: usize) -> (DuplexStream, JoinHandle<Outcome>) {
        let (peer, server) = tokio::io::duplex(1 << 16);
        let conn = tokio::spawn(driven(
            server,
            router,
            Arc::new(Semaphore::new(permits)),
            CancellationToken::new(),
        ));
        tokio::task::yield_now().await;
        (peer, conn)
    }

    /// Reads through the end of the reply head.
    async fn head(peer: &mut (impl AsyncRead + Unpin)) -> String {
        let mut out = Vec::new();
        let mut byte = [0u8; 1];
        while !out.ends_with(b"\r\n\r\n") {
            peer.read_exact(&mut byte).await.unwrap();
            out.push(byte[0]);
        }
        String::from_utf8(out).unwrap()
    }

    async fn text(peer: &mut (impl AsyncRead + Unpin), len: usize) -> String {
        let mut out = vec![0u8; len];
        peer.read_exact(&mut out).await.unwrap();
        String::from_utf8(out).unwrap()
    }

    async fn until_eof(peer: &mut DuplexStream) -> String {
        let mut out = Vec::new();
        peer.read_to_end(&mut out).await.unwrap();
        String::from_utf8(out).unwrap()
    }

    async fn frame(peer: &mut DuplexStream) -> (u8, u8, u32, Vec<u8>) {
        let mut h = [0u8; 9];
        peer.read_exact(&mut h).await.unwrap();
        let len = usize::from(h[0]) << 16 | usize::from(h[1]) << 8 | usize::from(h[2]);
        let mut payload = vec![0u8; len];
        peer.read_exact(&mut payload).await.unwrap();
        (
            h[3],
            h[4],
            u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & 0x7fff_ffff,
            payload,
        )
    }

    fn h2_frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let len = payload.len();
        let mut frame = vec![(len >> 16) as u8, (len >> 8) as u8, len as u8, kind, flags];
        frame.extend_from_slice(&stream.to_be_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    /// Whether a connection ended under a 30 second rule: hyper's own
    /// timeouts, or the IO layer's.
    fn timed_out(err: &(dyn std::error::Error + 'static)) -> bool {
        let mut source = Some(err);
        loop {
            let Some(err) = source else {
                return false;
            };
            if err
                .downcast_ref::<hyper::Error>()
                .is_some_and(hyper::Error::is_timeout)
                || err
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::TimedOut)
            {
                return true;
            }
            source = err.source();
        }
    }

    /// Prior-knowledge handshake from the client side: returns the server's
    /// SETTINGS entries and its connection WINDOW_UPDATE increment once the
    /// server's SETTINGS, its ack of ours and that update are in.
    async fn h2_handshake(peer: &mut DuplexStream) -> (Vec<(u16, u32)>, u32) {
        peer.write_all(PREFACE).await.unwrap();
        peer.write_all(&[0, 0, 0, 0x4, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        let mut seen = Vec::new();
        let mut acked = false;
        let mut connection_window = None;
        while connection_window.is_none() || !acked || seen.is_empty() {
            match tokio::time::timeout(Duration::from_secs(5), frame(peer))
                .await
                .expect("server announced its settings")
            {
                (0x4, 0, 0, payload) => seen.extend(settings(&payload)),
                (0x4, 1, 0, _) => acked = true,
                (0x8, 0, 0, payload) => {
                    connection_window = Some(u32::from_be_bytes([
                        payload[0], payload[1], payload[2], payload[3],
                    ]))
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
        (seen, connection_window.unwrap())
    }

    fn settings(payload: &[u8]) -> Vec<(u16, u32)> {
        let (entries, remainder) = payload.as_chunks::<6>();
        assert!(remainder.is_empty());
        entries
            .iter()
            .map(|e| {
                (
                    u16::from_be_bytes([e[0], e[1]]),
                    u32::from_be_bytes([e[2], e[3], e[4], e[5]]),
                )
            })
            .collect()
    }

    async fn h2_client<B>(
        peer: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    ) -> http2::SendRequest<B>
    where
        B: http_body::Body + Unpin + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let (sender, conn) = http2::Builder::new(TokioExecutor::new())
            .handshake(TokioIo::new(peer))
            .await
            .unwrap();
        tokio::spawn(conn);
        sender
    }

    fn request(uri: &str) -> hyper::Request<Full<Bytes>> {
        hyper::Request::builder()
            .uri(uri)
            .body(Full::new(Bytes::new()))
            .unwrap()
    }

    /// 1 000 bytes announced, 100 sent, the rest never arrives.
    fn stalled() -> hyper::Request<Stalled> {
        let chunks = stream::once(future::ready(Ok::<_, Infallible>(Bytes::from_static(
            &[0; 100],
        ))))
        .chain(stream::pending());
        hyper::Request::builder()
            .method("POST")
            .header("content-length", 1000)
            .body(Stalled::new(axum::body::Body::from_stream(chunks)))
            .unwrap()
    }

    fn ok() -> Router {
        Router::new().route("/", get(|| async { "ok" }))
    }

    fn too_large() -> Router {
        Router::new().route(
            "/",
            post(|| async { (StatusCode::PAYLOAD_TOO_LARGE, "too large") }),
        )
    }

    #[tokio::test]
    async fn accepted_sockets_disable_nagle_and_enable_keepalive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        assert!(!server.nodelay().unwrap());
        configure(&server).unwrap();
        assert!(server.nodelay().unwrap());
        assert!(SockRef::from(&server).keepalive().unwrap());
        drop(client);
    }

    #[tokio::test]
    async fn one_tcp_listener_serves_http1_and_h2c() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
        let router = ok().route(
            "/upload",
            post(|req: axum::extract::Request| async move {
                req.into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .len()
                    .to_string()
            }),
        );
        let server = tokio::spawn(serve(
            listener,
            4,
            router,
            CancellationToken::new(),
            async {
                let _ = stopped.await;
            },
        ));
        timeout(Duration::from_secs(5), async {
            let mut h1 = TcpStream::connect(addr).await.unwrap();
            let mut h2 = h2_client(TcpStream::connect(addr).await.unwrap()).await;
            h1.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
                .await
                .unwrap();
            assert!(head(&mut h1).await.starts_with("HTTP/1.1 200 OK"));
            assert_eq!(text(&mut h1, 2).await, "ok");
            // Larger than the stream window, so this must receive more credit.
            let size = 5 << 20;
            let upload = hyper::Request::post("/upload")
                .header("content-length", size)
                .body(Full::new(Bytes::from(vec![1; size])))
                .unwrap();
            let reply = h2.send_request(upload).await.unwrap();
            assert_eq!(reply.version(), Version::HTTP_2);
            assert_eq!(reply.status(), 200);
            assert_eq!(
                reply.into_body().collect().await.unwrap().to_bytes(),
                size.to_string()
            );
            shutdown.send(()).unwrap();
            server.await.unwrap().unwrap();
        })
        .await
        .expect("both protocols served and drained on shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn write_deadline_is_reset_by_progress_only() {
        let mut timer = None;
        let mut cx = Context::from_waker(std::task::Waker::noop());
        for _ in 0..3 {
            assert!(write_progress(&mut timer, &mut cx, Poll::Pending).is_pending());
            tokio::time::advance(IDLE - Duration::from_secs(1)).await;
            assert!(matches!(
                write_progress(&mut timer, &mut cx, Poll::Ready(Ok(1))),
                Poll::Ready(Ok(1))
            ));
        }
        assert!(write_progress(&mut timer, &mut cx, Poll::Pending).is_pending());
        tokio::time::advance(IDLE).await;
        assert!(
            matches!(write_progress(&mut timer, &mut cx, Poll::Pending), Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::TimedOut)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn header_budget_starts_at_accept_and_again_after_response() {
        for reused in [false, true] {
            let (mut peer, conn) = start(ok(), 4).await;
            if reused {
                peer.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
                    .await
                    .unwrap();
                assert!(head(&mut peer).await.starts_with("HTTP/1.1 200"));
                assert_eq!(text(&mut peer, 2).await, "ok");
            }
            // Waiting for a new request: partial heads arriving slowly still
            // hit the absolute deadline counted from the start of the wait.
            let t0 = tokio::time::Instant::now();
            tokio::time::advance(Duration::from_secs(10)).await;
            peer.write_all(b"GET / HTTP/1.1\r\nHost: ").await.unwrap();
            tokio::time::advance(Duration::from_secs(19)).await;
            assert!(!conn.is_finished());
            tokio::time::advance(Duration::from_secs(2)).await;
            let err = conn
                .await
                .unwrap()
                .expect_err("incomplete head outlived its deadline (reused={reused})");
            assert!(timed_out(err.as_ref()), "{err:?}");
            // Counted from the start of the wait, not from the first byte (t=10).
            assert!(
                t0.elapsed() <= Duration::from_secs(31),
                "{:?}",
                t0.elapsed()
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn http2_head_trickled_in_continuations_meets_the_same_deadline() {
        let (mut peer, conn) = start(ok(), 4).await;
        h2_handshake(&mut peer).await;
        let t0 = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_secs(10)).await;
        // HEADERS without END_HEADERS: an incomplete head on stream 1.
        let headers = h2_frame(0x1, 0x1, 1, &[0x82]); // :method GET
        peer.write_all(&headers).await.unwrap();
        tokio::time::advance(Duration::from_secs(19)).await;
        assert!(!conn.is_finished());
        tokio::time::advance(Duration::from_secs(2)).await;
        let err = conn
            .await
            .unwrap()
            .expect_err("incomplete head outlived its deadline");
        assert!(timed_out(err.as_ref()), "{err:?}");
        assert!(
            t0.elapsed() <= Duration::from_secs(31),
            "{:?}",
            t0.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn http1_requests_stay_http1_and_keep_their_connection() {
        let (mut peer, conn) = start(ok(), 4).await;
        for _ in 0..2 {
            peer.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
                .await
                .unwrap();
            let reply = head(&mut peer).await;
            assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
            assert!(!reply.to_ascii_lowercase().contains("connection:"));
            assert_eq!(text(&mut peer, 2).await, "ok");
        }
        assert!(!conn.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn http1_upgrade_to_h2c_is_answered_as_http1() {
        let (mut peer, conn) = start(ok(), 4).await;
        peer.write_all(
            b"GET / HTTP/1.1\r\nHost: x\r\nConnection: Upgrade, HTTP2-Settings\r\nUpgrade: h2c\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
        )
        .await
        .unwrap();
        let reply = head(&mut peer).await;
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
        assert!(!conn.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn http1_0_and_malformed_requests_keep_their_replies() {
        let (mut peer, conn) = start(ok(), 4).await;
        peer.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
        let reply = head(&mut peer).await;
        assert!(reply.starts_with("HTTP/1.0 200 OK\r\n"), "{reply}");
        assert_eq!(until_eof(&mut peer).await, "ok"); // HTTP/1.0 closes after the reply
        conn.await.unwrap().unwrap();

        let (mut peer, conn) = start(ok(), 4).await;
        peer.write_all(b"garbage\r\n\r\n").await.unwrap();
        let reply = head(&mut peer).await;
        assert!(reply.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{reply}");
        assert_eq!(until_eof(&mut peer).await, ""); // bare 400, no body
        let err = conn
            .await
            .unwrap()
            .expect_err("parse error ends the connection");
        assert!(
            err.downcast_ref::<hyper::Error>()
                .is_some_and(hyper::Error::is_parse),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn http1_accepts_an_extended_request_head_within_its_buffer() {
        let (mut peer, conn) = start(ok(), 4).await;
        let mut request = b"GET / HTTP/1.1\r\nHost: x\r\nX-Extension: ".to_vec();
        request.extend(std::iter::repeat_n(b'a', 80 << 10));
        request.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
        peer.write_all(&request).await.unwrap();
        let reply = head(&mut peer).await;
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        assert_eq!(text(&mut peer, 2).await, "ok");
        assert_eq!(until_eof(&mut peer).await, "");
        conn.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn http1_rejects_a_request_head_larger_than_its_read_buffer() {
        let (peer, conn) = start(ok(), 4).await;
        let mut request = b"GET / HTTP/1.1\r\nHost: x\r\nX-Test: ".to_vec();
        request.extend(std::iter::repeat_n(b'x', HTTP1_READ_BUFFER));
        request.extend_from_slice(b"\r\n\r\n");
        let (mut input, mut output) = tokio::io::split(peer);
        let (reply, _) = tokio::join!(head(&mut input), output.write_all(&request));
        assert!(reply.starts_with("HTTP/1.1 431"), "{reply}");
        assert!(conn.await.unwrap().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn http2_prior_knowledge_is_announced_with_bounded_settings() {
        let (mut peer, conn) = start(ok(), 4).await;
        let (seen, connection_window) = h2_handshake(&mut peer).await;
        let seen: std::collections::BTreeMap<u16, u32> = seen.into_iter().collect();
        // Pin the contract values independently of the configuration constants.
        assert_eq!(seen[&0x4], 4 << 20); // SETTINGS_INITIAL_WINDOW_SIZE
        assert_eq!(seen[&0x3], H2_MAX_STREAMS); // SETTINGS_MAX_CONCURRENT_STREAMS
        assert_eq!(connection_window + 65_535, 16 << 20);
        assert!(!conn.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn http2_requests_multiplex_and_carry_no_connection_headers() {
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let router = Router::new().route(
            "/",
            get(move || async move {
                barrier.wait().await;
                "ok"
            }),
        );
        let (peer, conn) = start(router, 4).await;
        let mut client = h2_client(peer).await;
        let requests = (0..3).map(|i| client.send_request(request(&format!("/?i={i}"))));
        for response in timeout(Duration::from_secs(1), future::join_all(requests))
            .await
            .expect("all three handlers run concurrently")
        {
            let response = response.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(response.version(), Version::HTTP_2);
            assert!(response.headers().get(CONNECTION).is_none());
            assert!(response.headers().get("date").is_some());
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                "ok"
            );
        }
        assert!(!conn.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn http2_long_poll_is_not_an_idle_connection_then_the_idle_connection_closes() {
        let started = Arc::new(tokio::sync::Notify::new());
        let router = Router::new().route(
            "/",
            get({
                let started = started.clone();
                move || async move {
                    started.notify_one();
                    tokio::time::sleep(Duration::from_secs(45)).await;
                    "polled"
                }
            }),
        );
        let (peer, conn) = start(router, 4).await;
        let mut client = h2_client(peer).await;
        let request = client.send_request(request("/"));
        tokio::pin!(request);
        started.notified().await;
        tokio::time::advance(Duration::from_secs(29)).await;
        assert!(!conn.is_finished()); // busy, not waiting: the 30 second rule does not apply
        tokio::time::advance(Duration::from_secs(16)).await;
        let response = tokio::time::timeout(Duration::from_secs(1), request)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "polled"
        );
        // No request in flight: the 30 second rule applies again, from the end of the reply.
        tokio::time::advance(Duration::from_secs(29)).await;
        assert!(!conn.is_finished());
        tokio::time::advance(Duration::from_secs(2)).await;
        let err = conn.await.unwrap().expect_err("idle connection closed");
        assert!(timed_out(err.as_ref()), "{err:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn http2_stalled_body_closes_the_connection_after_the_idle_deadline() {
        let router = Router::new().route(
            "/",
            post(|body: Bytes| async move { body.len().to_string() }),
        );
        let (peer, conn) = start(router, 4).await;
        let mut client = h2_client(peer).await;
        let request = client.send_request(stalled());
        tokio::pin!(request);
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(29)).await;
        assert!(!conn.is_finished());
        tokio::time::advance(Duration::from_secs(2)).await;
        let err = conn
            .await
            .unwrap()
            .expect_err("closed under the 30 second rule");
        assert!(timed_out(err.as_ref()), "{err:?}");
        assert!(
            tokio::time::timeout(Duration::from_secs(1), request)
                .await
                .map_or(true, |r| r.is_err())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_rejected_http1_reply_closes_and_drains_under_the_idle_rule() {
        let (mut peer, conn) = start(too_large(), 4).await;
        peer.write_all(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 1000000\r\n\r\n")
            .await
            .unwrap();
        peer.write_all(&[0u8; 100]).await.unwrap();
        let reply = head(&mut peer).await;
        assert!(reply.starts_with("HTTP/1.1 413"), "{reply}");
        assert!(reply.to_ascii_lowercase().contains("connection: close"));
        assert_eq!(text(&mut peer, 9).await, "too large");
        // Hyper is done; the drain keeps discarding without a total deadline...
        peer.write_all(&[0u8; 100]).await.unwrap();
        tokio::time::advance(Duration::from_secs(20)).await;
        peer.write_all(&[0u8; 100]).await.unwrap();
        tokio::time::advance(Duration::from_secs(20)).await;
        assert!(!conn.is_finished());
        // ...until 30 seconds without input.
        tokio::time::advance(Duration::from_secs(11)).await;
        conn.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_rejected_http2_reply_keeps_the_connection_usable() {
        let router = too_large().route("/ok", get(|| async { "ok" }));
        let (peer, conn) = start(router, 4).await;
        let mut client = h2_client(peer).await;
        let response = tokio::time::timeout(Duration::from_secs(1), client.send_request(stalled()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), 413);
        assert!(response.headers().get(CONNECTION).is_none());
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "too large"
        );
        let next = hyper::Request::get("/ok")
            .body(Stalled::new(axum::body::Body::empty()))
            .unwrap();
        let response = timeout(Duration::from_secs(1), client.send_request(next))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "ok"
        );
        assert!(!conn.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn http2_flow_control_stall_times_out_and_releases_response_permit() {
        let admission = Arc::new(Semaphore::new(1));
        let (peer, server) = tokio::io::duplex(1 << 16);
        let router = Router::new().route("/", get(|| async { vec![0u8; 16_384] }));
        let conn = tokio::spawn(driven(
            server,
            router,
            admission.clone(),
            CancellationToken::new(),
        ));
        let mut builder = http2::Builder::new(TokioExecutor::new());
        builder.initial_stream_window_size(0);
        let (mut client, driver) = builder.handshake(TokioIo::new(peer)).await.unwrap();
        tokio::spawn(driver);
        let response = client.send_request(request("/")).await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(admission.available_permits(), 0);
        tokio::time::advance(IDLE - Duration::from_secs(1)).await;
        assert!(!conn.is_finished());
        let err = timeout(Duration::from_secs(2), conn)
            .await
            .expect("no connection progress for 30 seconds")
            .unwrap()
            .expect_err("stalled response ends connection");
        assert!(timed_out(err.as_ref()), "{err:?}");
        assert_eq!(admission.available_permits(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_waiting_for_admission_is_not_an_idle_connection() {
        let slow = Router::new().route(
            "/",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(40)).await;
                "slow"
            }),
        );
        let admission = Arc::new(Semaphore::new(1));
        let (peer_a, server_a) = tokio::io::duplex(1 << 16);
        let conn_a = tokio::spawn(driven(
            server_a,
            slow,
            admission.clone(),
            CancellationToken::new(),
        ));
        let (peer_b, server_b) = tokio::io::duplex(1 << 16);
        let conn_b = tokio::spawn(driven(server_b, ok(), admission, CancellationToken::new()));
        tokio::task::yield_now().await;
        let mut a = h2_client(peer_a).await;
        let mut b = h2_client(peer_b).await;
        let first = a.send_request(request("/"));
        tokio::pin!(first);
        tokio::time::advance(Duration::from_secs(1)).await;
        // A holds the only permit: B is admitted only after A's response.
        let second = b.send_request(request("/"));
        tokio::pin!(second);
        tokio::time::advance(Duration::from_secs(35)).await;
        assert!(!conn_a.is_finished());
        assert!(!conn_b.is_finished()); // waiting like an unaccepted connection, not idle
        tokio::time::advance(Duration::from_secs(5)).await;
        let response = tokio::time::timeout(Duration::from_secs(1), first)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "slow"
        );
        let response = tokio::time::timeout(Duration::from_secs(1), second)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "ok"
        );
    }

    #[tokio::test]
    async fn http2_connection_close_header_triggers_graceful_shutdown() {
        let close_router = Router::new().route(
            "/close",
            get(|| async {
                let mut res = axum::response::Response::new(axum::body::Body::from("busy"));
                *res.status_mut() = hyper::StatusCode::TOO_MANY_REQUESTS;
                res.headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
                res
            }),
        );
        let (peer, server) = tokio::io::duplex(1 << 16);
        let conn = tokio::spawn(driven(
            server,
            close_router,
            Arc::new(Semaphore::new(4)),
            CancellationToken::new(),
        ));
        let mut client = h2_client(peer).await;
        let response = client.send_request(request("/close")).await.unwrap();
        assert_eq!(response.status(), hyper::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "busy"
        );
        // Server should have initiated graceful shutdown (GOAWAY) and closed.
        let result = tokio::time::timeout(Duration::from_secs(2), conn)
            .await
            .expect("H2 connection closes after connection: close reply")
            .unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn reject_drain_budget_matches_the_contract_cap_and_stays_within_admission() {
        assert_eq!(REJECT_DRAIN_BUDGET, 16 << 20);
        const { assert!(REJECT_DRAIN_BUDGET <= crate::blobs::MAX) };
    }

    #[tokio::test]
    async fn transport_window_accounting_saturates_and_releases_exactly_once() {
        let budget = Arc::new(Semaphore::new(TRANSPORT_BYTES));
        let mut leases = Vec::new();
        let capacity = TRANSPORT_BYTES / TRANSPORT_RESERVATION as usize;
        assert_eq!(capacity, 64);
        for n in 1..=capacity {
            leases.push(reserve_transport(budget.clone(), None).await);
            assert_eq!(
                budget.available_permits(),
                TRANSPORT_BYTES - n * TRANSPORT_RESERVATION as usize
            );
        }
        // No fifth driver can be constructed, regardless of request admission.
        let next = reserve_transport(budget.clone(), None);
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        let retained_body = leases.pop().unwrap();
        let driver = retained_body.clone();
        drop(driver);
        assert!(futures_util::poll!(&mut next).is_pending());
        drop(retained_body);
        let replacement = next.await;
        assert_eq!(budget.available_permits(), 0);
        drop(replacement);
        drop(leases);
        assert_eq!(budget.available_permits(), TRANSPORT_BYTES);

        // Cancelling an acquisition neither consumes nor leaks credit.
        let held = budget
            .clone()
            .acquire_many_owned(TRANSPORT_BYTES as u32)
            .await
            .unwrap();
        {
            let pending = reserve_transport(budget.clone(), None);
            tokio::pin!(pending);
            assert!(futures_util::poll!(&mut pending).is_pending());
        }
        drop(held);
        assert_eq!(budget.available_permits(), TRANSPORT_BYTES);
    }

    #[tokio::test]
    async fn h2_window_accounting_saturates_at_four_exact_windows() {
        let budget = Arc::new(Semaphore::new(TRANSPORT_BYTES));
        let h2_budget = Arc::new(Semaphore::new(H2_BUDGET_BYTES));
        let released = Arc::new(tokio::sync::Notify::new());
        let mut leases = Vec::new();
        for index in 1..=3 {
            let lease = reserve_transport(budget.clone(), Some(released.clone())).await;
            let (h2_p, t_p) =
                reserve_h2_window(budget.clone(), h2_budget.clone(), released.clone()).await;
            {
                let mut permits = lease.permits.lock().unwrap();
                permits.push(h2_p);
                permits.push(t_p);
            }
            leases.push(lease);
            assert_eq!(
                budget.available_permits(),
                TRANSPORT_BYTES - index * H2_CONNECTION_WINDOW as usize
            );
        }
        let next = reserve_h2_window(budget.clone(), h2_budget.clone(), released.clone());
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        drop(leases.pop());
        let (h2_p, t_p) = next.await;
        assert_eq!(
            budget.available_permits(),
            H1_HEADROOM_BYTES + TRANSPORT_RESERVATION as usize
        );
        drop((h2_p, t_p));
        drop(leases);
        assert_eq!(budget.available_permits(), TRANSPORT_BYTES);
    }

    #[tokio::test]
    async fn protocol_detection_prefix_is_replayed_without_loss() {
        let (mut peer, stream) = tokio::io::duplex(64);
        let prefix: [u8; H2_PREFACE.len()] = H2_PREFACE.try_into().unwrap();
        let mut io = PrefixedIo::new(stream, prefix, H2_PREFACE.len());
        peer.write_all(b"SETTINGS").await.unwrap();
        let mut got = vec![0; H2_PREFACE.len() + 8];
        io.read_exact(&mut got).await.unwrap();
        assert_eq!(&got[..H2_PREFACE.len()], H2_PREFACE);
        assert_eq!(&got[H2_PREFACE.len()..], b"SETTINGS");
    }

    #[tokio::test]
    async fn production_accept_waits_for_credit_then_serves_and_refunds() {
        // One ordinary loopback request, not a connection flood. Even a ready
        // listener must not be polled while another owner retains the budget.
        let budget = Arc::new(Semaphore::new(TRANSPORT_RESERVATION as usize));
        let held = reserve_transport(budget.clone(), None).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        peer.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let polls = Arc::new(AtomicUsize::new(0));
        let observed = polls.clone();
        let charged = budget.clone();
        let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = serve_with_budget(
            move |cx| {
                observed.fetch_add(1, Ordering::SeqCst);
                assert_eq!(charged.available_permits(), 0);
                listener.poll_accept(cx).map_ok(|(stream, _)| stream)
            },
            4,
            ok(),
            CancellationToken::new(),
            async {
                let _ = stopped.await;
            },
            budget.clone(),
            Arc::new(Semaphore::new(H2_BUDGET_BYTES)),
            Arc::new(tokio::sync::Notify::new()),
        );
        tokio::pin!(server);
        assert!(futures_util::poll!(&mut server).is_pending());
        assert_eq!(polls.load(Ordering::SeqCst), 0);
        drop(held);
        timeout(Duration::from_secs(5), async {
            let client = async {
                assert!(head(&mut peer).await.starts_with("HTTP/1.1 200 OK"));
                assert_eq!(text(&mut peer, 2).await, "ok");
                assert!(polls.load(Ordering::SeqCst) > 0);
                // A completed HTTP/1 request still holds its full H2-sized lease.
                assert_eq!(budget.available_permits(), 0);
                shutdown.send(()).unwrap();
            };
            let (result, ()) = tokio::join!(&mut server, client);
            result.unwrap();
        })
        .await
        .unwrap();
        assert_eq!(budget.available_permits(), TRANSPORT_RESERVATION as usize);
    }

    #[tokio::test(start_paused = true)]
    async fn production_accept_cancellation_and_errors_return_credit() {
        // Exercise the actual select loop at every pre-driver exit: waiting
        // for credit, waiting for accept, retryable error, and backoff error.
        for case in 0..4 {
            let budget = Arc::new(Semaphore::new(TRANSPORT_RESERVATION as usize));
            let held = if case == 0 {
                Some(reserve_transport(budget.clone(), None).await)
            } else {
                None
            };
            let polls = Arc::new(AtomicUsize::new(0));
            let observed = polls.clone();
            let charged = budget.clone();
            let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
            let server = serve_with_budget(
                move |_| {
                    let n = observed.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(charged.available_permits(), 0);
                    if n == 0 && case >= 2 {
                        Poll::Ready(Err(io::Error::from(if case == 2 {
                            io::ErrorKind::Interrupted
                        } else {
                            io::ErrorKind::OutOfMemory
                        })))
                    } else {
                        Poll::Pending
                    }
                },
                4,
                ok(),
                CancellationToken::new(),
                async {
                    let _ = stopped.await;
                },
                budget.clone(),
                Arc::new(Semaphore::new(H2_BUDGET_BYTES)),
                Arc::new(tokio::sync::Notify::new()),
            );
            tokio::pin!(server);
            assert!(futures_util::poll!(&mut server).is_pending());
            assert_eq!(polls.load(Ordering::SeqCst), [0, 1, 2, 1][case]);
            if case == 3 {
                // An accept error refunds before sleeping for resource backoff.
                assert_eq!(budget.available_permits(), TRANSPORT_RESERVATION as usize);
            }
            shutdown.send(()).unwrap();
            server.await.unwrap();
            drop(held);
            assert_eq!(budget.available_permits(), TRANSPORT_RESERVATION as usize);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn normal_h2_bodies_waiting_for_admission_keep_transport_leases() {
        let budget = Arc::new(Semaphore::new(2 * H2_CONNECTION_WINDOW as usize));
        let h2_budget = Arc::new(Semaphore::new(2 * H2_EXTRA_RESERVATION as usize));
        let admission = Arc::new(Semaphore::new(0));
        let router = Router::new().route("/", post(|body: Bytes| async move { body }));
        let mut clients = Vec::new();
        let mut drivers = Vec::new();
        for _ in 0..2 {
            let lease = reserve_transport(budget.clone(), None).await;
            let (h2_p, t_p) = reserve_h2_window(
                budget.clone(),
                h2_budget.clone(),
                Arc::new(tokio::sync::Notify::new()),
            )
            .await;
            {
                let mut permits = lease.permits.lock().unwrap();
                permits.push(h2_p);
                permits.push(t_p);
            }
            let (peer, server) = tokio::io::duplex(1 << 16);
            drivers.push(tokio::spawn(driven_with_lease(
                server,
                router.clone(),
                admission.clone(),
                lease,
                CancellationToken::new(),
                Instant::now(),
            )));
            clients.push(h2_client(peer).await);
        }
        assert_eq!(budget.available_permits(), 0);
        assert_eq!(h2_budget.available_permits(), 0);
        let mut replies = Vec::new();
        for client in &mut clients {
            replies.push(Box::pin(
                client.send_request(
                    hyper::Request::post("/")
                        .body(Full::new(Bytes::from(vec![7; 8192])))
                        .unwrap(),
                ),
            ));
        }
        tokio::task::yield_now().await;
        for reply in &mut replies {
            assert!(futures_util::poll!(reply).is_pending());
        }
        assert_eq!(budget.available_permits(), 0);
        admission.add_permits(2);
        for reply in replies {
            let response = reply.await.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                vec![7; 8192]
            );
        }
        // Completing requests must NOT release either connection lease.
        assert_eq!(budget.available_permits(), 0);
        assert_eq!(h2_budget.available_permits(), 0);
        drop(clients);
        for driver in drivers {
            driver.abort();
            let _ = driver.await;
        }
        tokio::task::yield_now().await;
        assert_eq!(
            budget.available_permits(),
            2 * H2_CONNECTION_WINDOW as usize
        );
        assert_eq!(
            h2_budget.available_permits(),
            2 * H2_EXTRA_RESERVATION as usize
        );
    }

    #[tokio::test(start_paused = true)]
    async fn frame_and_header_block_deadlines_are_absolute() {
        let mut progress = H2Progress::default();
        let mut cx = Context::from_waker(std::task::Waker::noop());
        progress.observe(PREFACE);
        // A normally fragmented header block. Completing a frame does not
        // reset the block deadline; completing END_HEADERS does clear it.
        progress.observe(&h2_frame(1, 0, 1, &[0x82]));
        assert!(!progress.expired(&mut cx));
        tokio::time::advance(Duration::from_secs(20)).await;
        progress.observe(&h2_frame(9, 0, 1, &[0x84]));
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(progress.expired(&mut cx));
        progress.observe(&h2_frame(9, 4, 1, &[]));
        assert!(!progress.expired(&mut cx));
        tokio::time::advance(IDLE * 2).await;
        assert!(!progress.expired(&mut cx)); // quiet busy connections are legal

        let frame = h2_frame(0, 0, 1, &[0; 16]);
        progress.observe(&frame[..1]);
        assert!(!progress.expired(&mut cx));
        tokio::time::advance(Duration::from_secs(20)).await;
        progress.observe(&frame[1..10]);
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(progress.expired(&mut cx)); // partial frame progress cannot renew
    }

    #[tokio::test(start_paused = true)]
    async fn progress_observer_accepts_every_normal_read_boundary() {
        let mut wire = PREFACE.to_vec();
        wire.extend(h2_frame(4, 0, 0, &[])); // SETTINGS
        wire.extend(h2_frame(1, 0, 1, &[0x82]));
        wire.extend(h2_frame(9, 4, 1, &[0x84]));
        wire.extend(h2_frame(0, 1, 1, &[7; 16]));
        for split in 0..=wire.len() {
            let mut progress = H2Progress::default();
            progress.observe(&wire[..split]);
            progress.observe(&wire[split..]);
            assert_eq!(progress.preface, PREFACE.len());
            assert_eq!(progress.used, 0);
            assert_eq!(progress.remaining, 0);
            assert!(progress.frame_timer.is_none());
            assert!(progress.headers_timer.is_none());
        }
        let mut progress = H2Progress::default();
        for byte in &wire {
            progress.observe(std::slice::from_ref(byte));
        }
        assert_eq!(progress.used, 0);
        assert!(progress.headers_timer.is_none());
        let mut h1 = H2Progress::default();
        h1.observe(b"POST / HTTP/1.1\r\n\r\n");
        h1.observe(&wire);
        assert!(h1.http1);
        assert!(h1.frame_timer.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn transport_lease_returns_on_eof_parse_error_and_timeout() {
        for input in [Some(&b""[..]), Some(&b"bad\r\n\r\n"[..]), None] {
            let budget = Arc::new(Semaphore::new(TRANSPORT_RESERVATION as usize));
            let lease = reserve_transport(budget.clone(), None).await;
            let (mut peer, server) = tokio::io::duplex(1024);
            let conn = tokio::spawn(driven_with_lease(
                server,
                ok(),
                Arc::new(Semaphore::new(1)),
                lease,
                CancellationToken::new(),
                Instant::now(),
            ));
            if let Some(input) = input {
                peer.write_all(input).await.unwrap();
                peer.shutdown().await.unwrap();
            }
            let result = timeout(IDLE + Duration::from_secs(1), conn)
                .await
                .unwrap()
                .unwrap();
            if input.is_none() {
                assert!(timed_out(result.unwrap_err().as_ref()));
            }
            assert_eq!(budget.available_permits(), TRANSPORT_RESERVATION as usize);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn busy_activity_cannot_disable_wire_progress_deadline() {
        let (_peer, server) = tokio::io::duplex(64);
        let activity = Arc::new(Activity::new());
        activity.http2.store(true, Ordering::Relaxed);
        let _busy = Counted::new(&activity, |a| &a.active);
        let mut io = ReadIdle {
            stream: server,
            _lease: reserve_transport(Arc::new(Semaphore::new(TRANSPORT_BYTES)), None).await,
            progress: H2Progress::default(),
            timer: None,
            write_timer: None,
            send_timer: None,
            send_phase: 0,
            head_timer: None,
            head_phase: 0,
            accepted_at: Instant::now(),
            activity: activity.clone(),
            rejected: Arc::new(AtomicBool::new(false)),
            stop: CancellationToken::new(),
            drain: None,
        };
        // Deterministic state seam: no network reproduction or load generator.
        io.progress.headers_timer = Some(Box::pin(sleep(IDLE)));
        let mut bytes = [0; 1];
        {
            let read = io.read(&mut bytes);
            tokio::pin!(read);
            assert!(futures_util::poll!(read).is_pending());
        }
        tokio::time::advance(IDLE).await;
        activity.head_completed();
        assert_eq!(
            io.read(&mut bytes).await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[tokio::test]
    async fn rejected_http1_releases_after_the_bounded_drain_cap() {
        let (mut peer, conn) = start(too_large(), 4).await;
        let size = REJECT_DRAIN_BUDGET;
        peer.write_all(
            format!(
                "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
                size + 1
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        assert!(head(&mut peer).await.starts_with("HTTP/1.1 413"));
        assert_eq!(text(&mut peer, 9).await, "too large");

        // Send exactly the maximum accepted body while keeping the write half
        // open. The server must release the rejected connection at its byte
        // budget, without waiting for EOF or the 30-second inactivity clock.
        timeout(Duration::from_secs(5), async {
            let chunk = [0; 8192];
            for _ in 0..(size as usize / chunk.len()) {
                peer.write_all(&chunk).await.unwrap();
            }
            conn.await.unwrap().unwrap();
        })
        .await
        .expect("bounded refusal drain must not wait for peer close");
    }

    #[tokio::test]
    async fn mixed_h2_credit_waiter_does_not_block_fresh_h1_traffic() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stopping = CancellationToken::new();
        let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(listener, 16, ok(), stopping.clone(), async {
            let _ = stopped.await;
        }));

        // 3 admitted H2 connections + 2 retained H1 keep-alive connections.
        let mut h2_senders = Vec::new();
        for _ in 0..3 {
            let stream = TcpStream::connect(addr).await.unwrap();
            let (mut sender, conn) = hyper::client::conn::http2::handshake(
                hyper_util::rt::TokioExecutor::new(),
                TokioIo::new(stream),
            )
            .await
            .unwrap();
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let res = sender
                .send_request(hyper::Request::new(Full::<Bytes>::new(Bytes::new())))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            h2_senders.push(sender);
        }

        let mut h1_peers = Vec::new();
        for _ in 0..2 {
            let mut peer = TcpStream::connect(addr).await.unwrap();
            peer.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
                .await
                .unwrap();
            assert!(head(&mut peer).await.starts_with("HTTP/1.1 200 OK"));
            assert_eq!(text(&mut peer, 2).await, "ok");
            h1_peers.push(peer);
        }

        // 4th H2 connection sends its preface and waits for H2 credit.
        let mut waiting_h2 = TcpStream::connect(addr).await.unwrap();
        waiting_h2.write_all(H2_PREFACE).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Fresh H1 connections must still be accepted and served immediately.
        for _ in 0..3 {
            let mut fresh = TcpStream::connect(addr).await.unwrap();
            fresh
                .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let reply = timeout(Duration::from_secs(2), head(&mut fresh))
                .await
                .expect("fresh H1 request must not be blocked by waiting H2 top-up");
            assert!(reply.starts_with("HTTP/1.1 200 OK"));
            assert_eq!(text(&mut fresh, 2).await, "ok");
        }

        // Dropping one admitted H2 connection unblocks the 4th H2 peer.
        drop(h2_senders.pop());
        let mut settings = [0u8; 9];
        timeout(Duration::from_secs(2), waiting_h2.read_exact(&mut settings))
            .await
            .expect("waiting H2 peer should receive server SETTINGS after credit frees")
            .unwrap();
        assert_eq!(settings[3], 4); // SETTINGS frame type

        drop(h1_peers);
        drop(h2_senders);
        drop(waiting_h2);
        stopping.cancel();
        let _ = shutdown.send(());
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn pre_hyper_waits_cancel_promptly_on_shutdown_and_refund_credit() {
        for case in ["preface_read", "h2_credit_wait"] {
            let transport = Arc::new(Semaphore::new(TRANSPORT_BYTES));
            let h2_budget = Arc::new(Semaphore::new(H2_BUDGET_BYTES));
            let released = Arc::new(tokio::sync::Notify::new());
            let held_h2 = if case == "h2_credit_wait" {
                Some(
                    h2_budget
                        .clone()
                        .acquire_many_owned(H2_BUDGET_BYTES as u32)
                        .await
                        .unwrap(),
                )
            } else {
                None
            };

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let stopping = CancellationToken::new();
            let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
            let server = tokio::spawn(serve_with_budget(
                move |cx| listener.poll_accept(cx).map_ok(|(stream, _)| stream),
                4,
                ok(),
                stopping.clone(),
                async {
                    let _ = stopped.await;
                },
                transport.clone(),
                h2_budget.clone(),
                released.clone(),
            ));

            let mut peer = TcpStream::connect(addr).await.unwrap();
            if case == "h2_credit_wait" {
                peer.write_all(H2_PREFACE).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(transport.available_permits() < TRANSPORT_BYTES);

            stopping.cancel();
            let _ = shutdown.send(());
            timeout(Duration::from_millis(500), server)
                .await
                .expect("shutdown must cancel pre-Hyper waits promptly")
                .unwrap()
                .unwrap();

            assert_eq!(transport.available_permits(), TRANSPORT_BYTES);
            drop(held_h2);
            drop(peer);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn h2_credit_wait_timeout_is_observable_and_refunds_credit() {
        let before = h2_credit_timeouts();
        let transport = Arc::new(Semaphore::new(TRANSPORT_BYTES));
        let h2_budget = Arc::new(Semaphore::new(H2_BUDGET_BYTES));
        let released = Arc::new(tokio::sync::Notify::new());
        let held_h2 = h2_budget
            .clone()
            .acquire_many_owned(H2_BUDGET_BYTES as u32)
            .await
            .unwrap();

        let stopping = CancellationToken::new();
        let (mut peer, server_stream) = tokio::io::duplex(1024);
        let lease = reserve_transport(transport.clone(), Some(released.clone())).await;
        let (wait_tx, wait_rx) = tokio::sync::oneshot::channel();
        *lease
            .credit_wait_pending
            .lock()
            .expect("transport lease poisoned") = Some(wait_tx);
        assert_eq!(
            transport.available_permits(),
            TRANSPORT_BYTES - TRANSPORT_RESERVATION as usize
        );

        let conn_handle = tokio::spawn(connection(
            server_stream,
            ok(),
            Arc::new(Semaphore::new(4)),
            lease,
            transport.clone(),
            h2_budget.clone(),
            released.clone(),
            stopping.clone(),
        ));

        peer.write_all(H2_PREFACE).await.unwrap();
        // Synchronize on this connection's own `timeout_at(reserve_h2_window)`
        // polling to `Pending` with its deadline armed.
        wait_rx.await.unwrap();

        tokio::time::advance(IDLE + Duration::from_millis(1)).await;

        let mut buf = [0u8; 1];
        assert_eq!(peer.read(&mut buf).await.unwrap(), 0);
        conn_handle.await.unwrap();

        assert_eq!(h2_credit_timeouts(), before + 1);
        assert_eq!(transport.available_permits(), TRANSPORT_BYTES);

        stopping.cancel();
        drop(held_h2);
        drop(peer);
    }
}
