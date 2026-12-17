use std::{
    io,
    net::{Shutdown, TcpStream},
    sync::{Arc, Condvar, Mutex, Weak},
    time::{Duration, Instant},
};

/// Sticky cancellation for disposable HTTP exchanges. The weak registrations
/// cannot keep a completed exchange's socket (or its descriptor number) alive.
pub struct TransportInterrupt {
    sockets: Mutex<Option<Vec<Weak<TcpStream>>>>,
    retired: tokio::sync::watch::Sender<bool>,
    wake: Condvar,
}
impl Default for TransportInterrupt {
    fn default() -> Self {
        Self::new()
    }
}
impl TransportInterrupt {
    pub fn new() -> Self {
        Self {
            sockets: Mutex::new(Some(Vec::new())),
            retired: tokio::sync::watch::channel(false).0,
            wake: Condvar::new(),
        }
    }
    pub fn interrupt(&self) {
        self.retired.send_replace(true);
        let taken = self.sockets.lock().unwrap().take();
        self.wake.notify_all();
        for socket in taken.into_iter().flatten().filter_map(|s| s.upgrade()) {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
    /// Sticky: once interrupted, every later exchange on a transport bound to
    /// this interrupt refuses before dialing or sending. Lets decorators and
    /// mock transports honour the same cancellation as the HTTP pool.
    pub fn is_interrupted(&self) -> bool {
        self.sockets.lock().unwrap().is_none()
    }
    /// Block for at most `timeout`, waking as soon as the interrupt fires.
    /// Returns `true` when interrupted (before or during the wait).
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let deadline = Instant::now().checked_add(timeout);
        let mut state = self.sockets.lock().unwrap();
        loop {
            if state.is_none() {
                return true;
            }
            let left = match deadline {
                Some(d) => d.saturating_duration_since(Instant::now()),
                None => timeout,
            };
            if left.is_zero() {
                return false;
            }
            state = self.wake.wait_timeout(state, left).unwrap().0;
        }
    }
    pub(crate) async fn retired(&self) -> io::Error {
        let mut rx = self.retired.subscribe();
        let _ = rx.wait_for(|retired| *retired).await;
        cancelled()
    }
    pub(crate) fn check(&self) -> io::Result<()> {
        self.sockets
            .lock()
            .unwrap()
            .as_ref()
            .map(|_| ())
            .ok_or_else(cancelled)
    }
    pub(crate) fn register(&self, socket: &TcpStream) -> io::Result<Arc<TcpStream>> {
        let mut state = self.sockets.lock().unwrap();
        let sockets = state.as_mut().ok_or_else(cancelled)?;
        sockets.retain(|s| s.strong_count() != 0);
        let socket = Arc::new(socket.try_clone()?);
        sockets.push(Arc::downgrade(&socket));
        Ok(socket)
    }
}
fn cancelled() -> io::Error {
    io::Error::other("transport retired")
}
