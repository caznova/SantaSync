//! Independent inactivity budgets for request reads and response writes.
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::{Sleep, sleep},
};

pub(super) struct IdleSocket {
    after_reply: Option<(Arc<AtomicBool>, Duration)>,
    socket: TcpStream,
    limit: Option<Duration>,
    wait: Option<Pin<Box<Sleep>>>,
    write_wait: Option<Pin<Box<Sleep>>>,
    pub(super) active_reads: Arc<AtomicUsize>,
    pub(super) expired: Arc<AtomicBool>,
}
impl IdleSocket {
    pub(super) fn new(
        socket: TcpStream,
        limit: Option<Duration>,
        after_reply: Option<(Arc<AtomicBool>, Duration)>,
    ) -> Self {
        Self {
            after_reply,
            socket,
            limit,
            wait: None,
            write_wait: None,
            expired: Default::default(),
            active_reads: Default::default(),
        }
    }
}
fn stalled(
    wait: &mut Option<Pin<Box<Sleep>>>,
    limit: Option<Duration>,
    cx: &mut Context<'_>,
) -> bool {
    limit.is_some_and(|limit| {
        wait.get_or_insert_with(|| Box::pin(sleep(limit)))
            .as_mut()
            .poll(cx)
            .is_ready()
    })
}

impl IdleSocket {
    fn write_progress(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if result.is_ready() {
            self.write_wait = None;
        } else if stalled(&mut self.write_wait, self.limit, cx) {
            self.expired.store(true, Ordering::Relaxed);
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        result
    }
}

impl AsyncRead for IdleSocket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.socket).poll_read(cx, buf) {
            Poll::Pending => {
                let limit = self
                    .after_reply
                    .as_ref()
                    .filter(|(armed, _)| armed.load(Ordering::Relaxed))
                    .map(|(_, duration)| *duration)
                    .or(self.limit);
                // Unlike HTTP/1.1, the H2 driver keeps polling the socket
                // for other streams during a dispatched long poll.
                if self.active_reads.load(Ordering::Relaxed) > 0 {
                    self.wait = None;
                    return Poll::Pending;
                }
                if stalled(&mut self.wait, limit, cx) {
                    self.expired.store(true, Ordering::Relaxed);
                    return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
                }
                Poll::Pending
            }
            ready => {
                self.wait = None;
                ready
            }
        }
    }
}
impl AsyncWrite for IdleSocket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.socket).poll_write(cx, buf);
        self.write_progress(cx, result)
    }
    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.socket).poll_write_vectored(cx, bufs);
        self.write_progress(cx, result)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}
