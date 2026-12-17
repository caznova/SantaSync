//! Let Hyper frame every request, including subsequent requests on a pooled socket.
//! Unsupported transfer codings rejected by its parser get a bare 400 and EOF.
use super::{Disconnect, Shared, wire};
use axum::{body::Body, extract::State};
use hyper::body::{Body as HttpBody, Bytes, Frame, Incoming, SizeHint};
use hyper::header::{self, HeaderValue};
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::{rt::TokioExecutor, server::conn::auto};
use std::{
    io,
    pin::Pin,
    sync::Arc,
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Poll},
    time::Duration,
};
use tokio::io::AsyncReadExt;
use tokio::{
    net::TcpListener,
    task::{JoinError, JoinSet},
};

/// Dropping a socket with unread bytes can reset it before a writing client
/// sees the refusal. Discard at most one maximum blob, without parsing it.
const LINGER_BYTES: u64 = 16 * 1024 * 1024;

/// The request body as the handler sees it; records whether the handler dropped it before its end.
struct Watched {
    body: Incoming,
    unread: Arc<AtomicBool>,
}
impl HttpBody for Watched {
    type Data = Bytes;
    type Error = hyper::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
impl Drop for Watched {
    fn drop(&mut self) {
        if !self.body.is_end_stream() {
            self.unread.store(true, Ordering::Relaxed);
        }
    }
}

async fn linger(socket: &mut super::idle::IdleSocket) {
    // Hyper already flushed and half-closed the write side. Read through the
    // normal inactivity timer, so progress does not spend a total time budget.
    let mut input = socket.take(LINGER_BYTES);
    let mut buf = [0; 8192];
    while matches!(input.read(&mut buf).await, Ok(n) if n > 0) {}
}

fn check_task(result: Result<(), JoinError>) {
    if let Err(e) = result
        && e.is_panic()
    {
        std::panic::resume_unwind(e.into_panic());
    }
}

async fn accept_socket<T>(mut accept: impl AsyncFnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match accept().await {
            Ok(value) => return Ok(value),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
        }
    }
}

pub(super) async fn serve(
    listener: TcpListener,
    state: Arc<Shared>,
    idle: Option<Duration>,
    mut first_keep_alive: Option<Duration>,
) -> io::Result<()> {
    let mut shutdown = state.shutdown.clone();
    let mut tasks = JoinSet::new();
    loop {
        let (socket, _) = tokio::select! {
            _ = shutdown.changed() => break,
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {check_task(result); continue;},
            accepted = accept_socket(async || listener.accept().await) => accepted?,
        };
        socket.set_nodelay(true)?;
        // Auto owns its I/O. Retain a descriptor for bounded draining only after
        // Hyper has finished; it is never read concurrently with the parser.
        let socket = socket.into_std()?;
        let drain = tokio::net::TcpStream::from_std(socket.try_clone()?)?;
        let socket = tokio::net::TcpStream::from_std(socket)?;
        state.accepted.fetch_add(1, Ordering::Relaxed);
        let state = state.clone();
        let keep_alive = first_keep_alive.take();
        tasks.spawn(async move {
            let armed = Arc::new(AtomicBool::new(false));
            let after_reply = keep_alive.map(|limit| (armed.clone(), limit));
            let rejected = Arc::new(AtomicBool::new(false));
            let refused = rejected.clone();
            let signal = armed.clone();
            let socket = super::idle::IdleSocket::new(socket, idle, after_reply.clone());
            let active = socket.active_reads.clone();
            let shared = state.clone();
            let service = service_fn(move |r: hyper::Request<hyper::body::Incoming>| {
                let state = shared.clone();
                let rejected = refused.clone();
                let signal = signal.clone();
                let http1 = r.version() != hyper::Version::HTTP_2;
                let active = active.clone();
                async move {
                    // Only completed request bodies qualify. A stalled upload
                    // must still be subject to the ingress deadline.
                    let _busy = (!http1 && r.body().is_end_stream()).then(|| {
                        struct Busy(Arc<std::sync::atomic::AtomicUsize>);
                        impl Drop for Busy {
                            fn drop(&mut self) {
                                self.0.fetch_sub(1, Ordering::Relaxed);
                            }
                        }
                        active.fetch_add(1, Ordering::Relaxed);
                        Busy(active)
                    });
                    let disconnect = state.disconnect.lock().unwrap().take();
                    if disconnect == Some(Disconnect::BeforeDispatch) {
                        return Err(io::Error::other("injected disconnect"));
                    }
                    let unread = Arc::new(AtomicBool::new(false));
                    let watch = unread.clone();
                    let request = r.map(|body| {
                        Body::new(Watched {
                            body,
                            unread: watch,
                        })
                    });
                    let mut reply = wire::handle(State(state), request).await;
                    if disconnect == Some(Disconnect::AfterDispatch) {
                        return Err(io::Error::other("injected lost reply"));
                    }
                    // A reply decided before the request body was read ends the connection, as on the
                    // real server: say so, or the client sends its next request into a closing socket.
                    if http1
                        && (unread.load(Ordering::Relaxed)
                            || matches!(reply.status().as_u16(), 400 | 411 | 413))
                    {
                        rejected.store(true, Ordering::Relaxed);
                        reply
                            .headers_mut()
                            .insert(header::CONNECTION, HeaderValue::from_static("close"));
                    }
                    if keep_alive.is_some() {
                        signal.store(true, Ordering::Relaxed);
                    }
                    Ok(reply)
                }
            });
            let expiry = socket.expired.clone();
            let mut shutdown = state.shutdown.clone();
            let result = {
                let mut builder = auto::Builder::new(TokioExecutor::new());
                builder
                    .http2()
                    .initial_stream_window_size(4 << 20)
                    .initial_connection_window_size(16 << 20);
                builder
                    .http1()
                    .half_close(true) // no speculative reads during a long poll or download
                    .timer(TokioTimer::new())
                    .header_read_timeout(idle)
                    .max_buf_size(256 * 1024); // finite release request-head cap.
                let conn = builder.serve_connection(TokioIo::new(socket), service);
                tokio::pin!(conn);
                tokio::select! {
                    result = &mut conn => result,
                    _ = shutdown.changed() => {
                        conn.as_mut().graceful_shutdown();
                        conn.await
                    }
                }
            };
            // Hyper can emit its own early 400 (e.g. a bad request line) before
            // calling the service. The peer can still be writing the header
            // fields: dropping the socket now can reset away that bare reply.
            let parse_refusal = result.as_ref().is_err_and(|e| {
                e.downcast_ref::<hyper::Error>()
                    .is_some_and(hyper::Error::is_parse)
            });
            let expired = expiry.load(Ordering::Relaxed)
                || result.is_err_and(|e| {
                    e.downcast_ref::<hyper::Error>()
                        .is_some_and(hyper::Error::is_timeout)
                });
            if (rejected.load(Ordering::Relaxed) || parse_refusal) && !expired {
                let mut socket = super::idle::IdleSocket::new(drain, idle, after_reply);
                tokio::select! {
                    _ = linger(&mut socket) => (),
                    _ = shutdown.changed() => (),
                }
            }

            if expired {
                state.idle_closes.fetch_add(1, Ordering::Relaxed);
            }
        });
    }
    drop(listener);
    let drain = async {
        while let Some(result) = tasks.join_next().await {
            check_task(result);
        }
    };
    if tokio::time::timeout(Duration::from_secs(30), drain)
        .await
        .is_err()
    {
        tasks.abort_all();
        while let Some(result) = tasks.join_next().await {
            check_task(result);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn listener_survives_transient_accept_error() {
        let mut attempts = 0;
        let accepted = accept_socket(async || {
            attempts += 1;
            if attempts == 1 {
                Err(io::ErrorKind::ConnectionAborted.into())
            } else {
                Ok(42)
            }
        })
        .await;
        assert_eq!(accepted.unwrap(), 42);
    }
}
