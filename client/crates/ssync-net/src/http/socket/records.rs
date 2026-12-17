//! A rustls IoState reports pending plaintext, but not a *partial encrypted*
//! record in its deframer. Never read across record boundaries on a connection
//! that may be pooled as HTTP/1.1, including during the ALPN handshake. Thus
//! an extra (even incomplete) record stays visible to the pool's TCP peek.
use std::{
    io::{self, Read, Write},
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub(super) struct RecordIo<T> {
    pub inner: T,
    header: [u8; 5],
    filled: usize,
    remaining: usize,
    pub unrestricted: bool,
    pub tls_gate: Option<super::h2::TlsGate>,
    pub write_guard: Option<WriteGuard>,
}
#[derive(Clone)]
pub(super) struct WriteGuard {
    pub since: std::time::Duration,
    pub idle: std::time::Duration,
    pub now: fn() -> Option<std::time::Duration>,
    pub stale: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl WriteGuard {
    pub fn check(&self) -> io::Result<()> {
        if (self.now)()
            .and_then(|now| now.checked_sub(self.since))
            .is_some_and(|age| age < self.idle)
        {
            Ok(())
        } else {
            self.stale.store(true, std::sync::atomic::Ordering::Release);
            Err(io::ErrorKind::TimedOut.into())
        }
    }
}
impl<T> RecordIo<T> {
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            header: [0; 5],
            filled: 0,
            remaining: 0,
            unrestricted: false,
            tls_gate: None,
            write_guard: None,
        }
    }
    pub fn at_boundary(&self) -> bool {
        !self.unrestricted && self.filled == 0 && self.remaining == 0
    }
    pub fn try_map<U>(self, f: impl FnOnce(T) -> io::Result<U>) -> io::Result<RecordIo<U>> {
        Ok(RecordIo {
            inner: f(self.inner)?,
            header: self.header,
            filled: self.filled,
            remaining: self.remaining,
            unrestricted: self.unrestricted,
            tls_gate: self.tls_gate,
            write_guard: self.write_guard,
        })
    }
    fn limit(&self) -> usize {
        if self.unrestricted {
            usize::MAX
        } else if self.remaining > 0 {
            self.remaining
        } else {
            5 - self.filled
        }
    }
    fn consumed(&mut self, b: &[u8]) {
        if self.unrestricted {
            return;
        }
        if self.remaining > 0 {
            self.remaining -= b.len();
        } else {
            self.header[self.filled..self.filled + b.len()].copy_from_slice(b);
            self.filled += b.len();
            if self.filled == 5 {
                self.remaining = u16::from_be_bytes([self.header[3], self.header[4]]) as usize;
                self.filled = 0;
            }
        }
    }
}
#[test]
fn expired_first_write_guard_stops_before_the_transport_write() {
    use std::{
        io::Cursor,
        sync::{Arc, atomic::AtomicBool},
        time::Duration,
    };
    fn now() -> Option<Duration> {
        Some(Duration::from_secs(20))
    }
    let stale = Arc::new(AtomicBool::new(false));
    let mut io = RecordIo::new(Cursor::new(Vec::new()));
    io.write_guard = Some(WriteGuard {
        since: Duration::ZERO,
        idle: Duration::from_secs(15),
        now,
        stale: stale.clone(),
    });
    assert_eq!(
        io.write(b"request").unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert!(stale.load(std::sync::atomic::Ordering::Acquire));
    assert!(io.inner.get_ref().is_empty());
}

#[test]
fn transport_handoff_preserves_record_progress() {
    let mut tracker = RecordIo::new(&[23, 3, 3, 0, 2, 10, 11][..]);
    tracker.read_exact(&mut [0; 3]).unwrap();
    let mut tracker = tracker.try_map(|io| Ok(io::Cursor::new(io))).unwrap();
    assert!(!tracker.at_boundary());
    tracker.read_exact(&mut [0; 2]).unwrap();
    assert!(!tracker.at_boundary());
    tracker.read_exact(&mut [0; 2]).unwrap();
    assert!(tracker.at_boundary());
}

impl<T: Read> Read for RecordIo<T> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let limit = self.limit().min(b.len());
        let n = self.inner.read(&mut b[..limit])?;
        self.consumed(&b[..n]);
        Ok(n)
    }
}
impl<T: Write> Write for RecordIo<T> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if let Some(guard) = &self.write_guard {
            guard.check()?;
        }
        let n = self.inner.write(b)?;
        if n > 0 {
            self.write_guard = None;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
impl<T: AsyncRead + Unpin> AsyncRead for RecordIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.unrestricted {
            return Pin::new(&mut self.inner).poll_read(cx, buf);
        }
        let limit = self.limit().min(buf.remaining());
        let mut part = ReadBuf::new(buf.initialize_unfilled_to(limit));
        std::task::ready!(Pin::new(&mut self.inner).poll_read(cx, &mut part))?;
        let n = part.filled().len();
        self.consumed(part.filled());
        buf.advance(n);
        Poll::Ready(Ok(()))
    }
}
impl<T: AsyncWrite + Unpin> AsyncWrite for RecordIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        b: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.as_mut().get_mut();
        if let Some(gate) = &this.tls_gate {
            gate.write(|| Pin::new(&mut this.inner).poll_write(cx, b))
        } else {
            Pin::new(&mut this.inner).poll_write(cx, b)
        }
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
