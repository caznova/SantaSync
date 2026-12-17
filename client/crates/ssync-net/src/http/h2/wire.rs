//! Observe the local h2 encoder at the transport boundary. Queue admission is
//! neither the first HEADERS write nor the flush of the last DATA frame.
use super::*;
use std::{
    collections::HashMap,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Poll, ready},
};
use tokio::{io::ReadBuf, sync::oneshot};

#[derive(Clone)]
struct Guard {
    since: Duration,
    idle: Duration,
    stale: Arc<AtomicBool>,
}
impl Guard {
    fn check(&self) -> io::Result<()> {
        if super::super::socket::idle_time()
            .and_then(|now| now.checked_sub(self.since))
            .is_some_and(|age| age < self.idle)
        {
            Ok(())
        } else {
            self.stale.store(true, Ordering::Release);
            Err(io::ErrorKind::TimedOut.into())
        }
    }
}
// rustls may accept plaintext even when its socket write is pending. Keep
// the same guard at the TCP boundary until ciphertext actually starts.
#[derive(Clone, Default)]
pub(in crate::http) struct TlsGate(Arc<Mutex<Option<Guard>>>);
impl TlsGate {
    pub(in crate::http) fn write(
        &self,
        f: impl FnOnce() -> Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        let mut g = self.0.lock().unwrap();
        if let Some(g) = g.as_ref() {
            g.check()?;
        }
        let n = ready!(f())?;
        if n > 0 {
            *g = None;
        }
        Poll::Ready(Ok(n))
    }
}

#[derive(Default)]
pub(super) struct Writes {
    streams: HashMap<u32, Ticket>,
    active: HashMap<u32, u8>,
}
impl Writes {
    pub fn active(&self) -> bool {
        !self.active.is_empty()
    }
    pub fn open_count(&self) -> usize {
        self.active.len()
    }
    fn observe(&mut self, id: u32, end: bool, reset: bool, outbound: bool) {
        if reset {
            self.active.remove(&id);
        } else if end && let Some(halves) = self.active.get_mut(&id) {
            // Ignore late frames for an already reset stream.
            *halves |= if outbound { 1 } else { 2 };
            if *halves == 3 {
                self.active.remove(&id);
            }
        }
    }
}
struct Ticket {
    // Only an open on an idle connection needs a first-byte guard.
    deadline: Option<(Duration, Duration)>,
    stale: Arc<AtomicBool>,
    flushed: oneshot::Sender<()>,
}
impl Writes {
    pub fn guarded(&mut self) -> bool {
        self.streams.retain(|_, t| !t.flushed.is_closed());
        self.streams.values().any(|t| t.deadline.is_some())
    }
    pub fn register(
        &mut self,
        id: u32,
        deadline: Option<(Duration, Duration)>,
        stale: Arc<AtomicBool>,
    ) -> oneshot::Receiver<()> {
        let (flushed, rx) = oneshot::channel();
        self.active.insert(id, 0);
        self.streams.insert(
            id,
            Ticket {
                deadline,
                stale,
                flushed,
            },
        );
        rx
    }
}

pub(super) struct Wire<T> {
    inner: T,
    writes: Arc<Mutex<Writes>>,
    tls_gate: Option<TlsGate>,
    remaining: usize,
    ends: Option<u32>,
    continued_end: Option<u32>,
    pending_flush: Vec<oneshot::Sender<()>>,
    read_header: [u8; 9],
    read_filled: usize,
    read_remaining: usize,
    read_stream: u32,
    read_end: bool,
    read_reset: bool,
    read_headers_end: Option<u32>,
    write_reset: bool,
}
impl<T> Wire<T> {
    fn observe_read(&mut self, bytes: &[u8]) {
        let mut offset = 0;
        while offset < bytes.len() {
            if self.read_remaining > 0 {
                let n = self.read_remaining.min(bytes.len() - offset);
                self.read_remaining -= n;
                offset += n;
                if self.read_remaining == 0 && self.read_end {
                    self.writes.lock().unwrap().observe(
                        self.read_stream,
                        self.read_end,
                        self.read_reset,
                        false,
                    );
                }
            } else {
                let n = (9 - self.read_filled).min(bytes.len() - offset);
                self.read_header[self.read_filled..self.read_filled + n]
                    .copy_from_slice(&bytes[offset..offset + n]);
                self.read_filled += n;
                offset += n;
                if self.read_filled == 9 {
                    self.read_filled = 0;
                    self.read_remaining = usize::from(self.read_header[0]) << 16
                        | usize::from(self.read_header[1]) << 8
                        | usize::from(self.read_header[2]);
                    self.read_stream =
                        u32::from_be_bytes(self.read_header[5..9].try_into().unwrap())
                            & 0x7fff_ffff;
                    self.read_end = (matches!(self.read_header[3], 0 | 1)
                        && self.read_header[4] & 1 != 0)
                        || self.read_header[3] == 3;
                    let kind = self.read_header[3];
                    let flags = self.read_header[4];
                    self.read_reset = kind == 3;
                    self.read_end = if kind == 1 && flags & 1 != 0 {
                        if flags & 4 != 0 {
                            true
                        } else {
                            self.read_headers_end = Some(self.read_stream);
                            false
                        }
                    } else if kind == 9 && flags & 4 != 0 {
                        self.read_headers_end.take() == Some(self.read_stream)
                    } else {
                        kind == 0 && flags & 1 != 0 || self.read_reset
                    };
                    if self.read_remaining == 0 && self.read_end {
                        self.writes.lock().unwrap().observe(
                            self.read_stream,
                            self.read_end,
                            self.read_reset,
                            false,
                        );
                    }
                }
            }
        }
    }
    pub fn new(inner: T, writes: Arc<Mutex<Writes>>, tls_gate: Option<TlsGate>) -> Self {
        Self {
            inner,
            writes,
            tls_gate,
            remaining: 24,
            ends: None,
            continued_end: None,
            pending_flush: Vec::new(),
            read_header: [0; 9],
            read_filled: 0,
            read_remaining: 0,
            read_stream: 0,
            read_end: false,
            read_reset: false,
            read_headers_end: None,
            write_reset: false,
        }
    }
}
impl<T: AsyncRead + Unpin> AsyncRead for Wire<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &result {
            self.observe_read(&buf.filled()[before..]);
        }
        result
    }
}
impl<T: AsyncWrite + Unpin> AsyncWrite for Wire<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        // h2's encoder emits a contiguous nine-byte frame header. Limit each
        // write to one frame so a partial/Pending write cannot skip a guard.
        let start = self.remaining == 0;
        let (size, kind, flags, id) = if start {
            if buf.len() < 9 {
                return Poll::Ready(Err(io::ErrorKind::InvalidData.into()));
            }
            (
                9 + u32::from_be_bytes([0, buf[0], buf[1], buf[2]]) as usize,
                buf[3],
                buf[4],
                u32::from_be_bytes(buf[5..9].try_into().unwrap()),
            )
        } else {
            (self.remaining, 255, 0, 0)
        };
        if kind == 1 {
            let guard = self.writes.lock().unwrap().streams.get(&id).and_then(|t| {
                t.deadline.map(|(since, idle)| Guard {
                    since,
                    idle,
                    stale: t.stale.clone(),
                })
            });
            if let Some(g) = guard {
                if self.tls_gate.is_some() {
                    // Drain unrelated records before arming the ciphertext guard.
                    ready!(Pin::new(&mut self.inner).poll_flush(cx))?;
                }
                g.check()?;
                if let Some(tls) = &self.tls_gate {
                    *tls.0.lock().unwrap() = Some(g);
                }
            }
        }
        let n = ready!(Pin::new(&mut self.inner).poll_write(cx, &buf[..buf.len().min(size)]))?;
        if n == 0 {
            return Poll::Ready(Ok(0));
        }
        if kind == 3 && start {
            self.write_reset = true;
        }
        if kind == 1
            && let Some(t) = self.writes.lock().unwrap().streams.get_mut(&id)
        {
            t.deadline = None;
        }
        if kind == 3 {
            self.ends = Some(id);
        } else if matches!(kind, 0 | 1) && flags & 1 != 0 {
            if kind == 1 && flags & 4 == 0 {
                self.continued_end = Some(id);
            } else {
                self.ends = Some(id);
            }
        } else if kind == 9 && flags & 4 != 0 {
            self.ends = self.continued_end.take();
        }
        self.remaining = size - n;
        if self.remaining == 0
            && let Some(id) = self.ends.take()
        {
            let t = self.writes.lock().unwrap().streams.remove(&id);
            if self.write_reset {
                self.writes.lock().unwrap().observe(id, false, true, true);
                self.write_reset = false;
            } else {
                self.writes.lock().unwrap().observe(id, true, false, true);
                if let Some(t) = t {
                    self.pending_flush.push(t.flushed);
                }
            }
        }
        Poll::Ready(Ok(n))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(Pin::new(&mut self.inner).poll_flush(cx))?;
        for tx in self.pending_flush.drain(..) {
            let _ = tx.send(());
        }
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn active_streams_end_only_after_both_halves_or_reset() {
        let mut writes = Writes::default();
        writes.active.insert(1, 0);
        writes.observe(1, true, false, true);
        assert!(writes.active());
        writes.observe(1, true, false, false);
        assert!(!writes.active());
        writes.active.insert(3, 0);
        writes.observe(3, false, true, true);
        assert_eq!(writes.open_count(), 0);
        writes.observe(3, true, false, false); // Late END_STREAM racing our reset.
        assert_eq!(writes.open_count(), 0);
    }

    #[test]
    fn tls_guard_survives_pending_and_clears_only_after_a_socket_write() {
        let stale = Arc::new(AtomicBool::new(false));
        let gate = TlsGate::default();
        *gate.0.lock().unwrap() = Some(Guard {
            since: super::super::super::socket::idle_time().unwrap(),
            idle: Duration::from_secs(30),
            stale: stale.clone(),
        });
        assert!(gate.write(|| Poll::Pending).is_pending());
        assert!(gate.0.lock().unwrap().is_some());
        // Expiry while rustls has buffered plaintext must reject the later
        // ciphertext write, without invoking the socket writer.
        gate.0.lock().unwrap().as_mut().unwrap().idle = Duration::ZERO;
        assert!(matches!(
            gate.write(|| panic!("expired ciphertext reached the socket")),
            Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::TimedOut
        ));
        assert!(stale.load(Ordering::Acquire));
        gate.0.lock().unwrap().as_mut().unwrap().idle = Duration::from_secs(30);
        assert!(matches!(
            gate.write(|| Poll::Ready(Ok(0))),
            Poll::Ready(Ok(0))
        ));
        assert!(gate.0.lock().unwrap().is_some());
        assert!(matches!(
            gate.write(|| Poll::Ready(Ok(1))),
            Poll::Ready(Ok(1))
        ));
        assert!(gate.0.lock().unwrap().is_none());
    }

    #[test]
    fn end_stream_receipt_requires_complete_frame_and_transport_flush() {
        wait(Duration::from_secs(5), async {
            let writes = Arc::new(Mutex::new(Writes::default()));
            let mut io = Wire::new(tokio::io::sink(), writes.clone(), None);
            io.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await?;
            let mut receipt = writes.lock().unwrap().register(1, None, Arc::default());
            // END_STREAM on HEADERS must include its CONTINUATION block.
            io.write_all(&[0, 0, 1, 1, 1, 0, 0, 0, 1]).await?;
            io.flush().await?;
            assert!(matches!(
                receipt.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            io.write_all(&[0]).await?;
            io.flush().await?;
            assert!(matches!(
                receipt.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            io.write_all(&[0, 0, 1, 9, 4, 0, 0, 0, 1]).await?;
            io.write_all(&[0]).await?;
            assert!(matches!(
                receipt.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            io.flush().await?;
            assert_eq!(receipt.try_recv(), Ok(()));
            Ok(())
        })
        .unwrap();
    }
}
