//! Per-origin, blocking I/O. The exchange owns its transport from request write
//! through body validation (including the exceptional bare-400 EOF check).
use std::{
    io::{self, BufRead, Read, Write},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use ureq::{
    config::Config,
    http::Uri,
    unversioned::{
        resolver::{DefaultResolver, Resolver},
        transport::NextTimeout,
    },
};

mod dial;
mod records;
use records::RecordIo;
#[cfg(test)]
mod tls_tests;

#[test]
fn delayed_consumption_and_checkin_do_not_restart_the_idle_clock() {
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let idle = Duration::from_millis(50);
    let pool = Pool::new(
        Config::builder()
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(10)))
            .max_idle_age(idle)
            .build(),
    );
    let mut socket = pool.connect(&uri).unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    peer.write_all(b"x").unwrap();
    assert_eq!(socket.fill_buf().unwrap(), b"x");
    // The reply is already in userspace. Delayed validation is not new I/O.
    std::thread::sleep(idle);
    let mut last_byte = [0];
    socket.read_exact(&mut last_byte).unwrap();
    assert_eq!(last_byte, *b"x");
    pool.recycle(socket);
    assert!(
        pool.take_idle().is_none(),
        "check-in revived an expired connection"
    );
}

#[test]
fn suspended_time_expires_a_checked_in_connection() {
    use std::{cell::Cell, net::TcpListener};
    thread_local! { static BOOT: Cell<Duration> = const { Cell::new(Duration::ZERO) }; }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let mut pool = Pool::new(
        Config::builder()
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(10)))
            .max_idle_age(Duration::from_secs(15))
            .build(),
    );
    pool.idle_now = || Some(BOOT.get());
    let socket = pool.connect(&uri).unwrap();
    let (_open_peer, _) = listener.accept().unwrap();
    pool.recycle(socket);
    assert_eq!(pool.idle.lock().unwrap().len(), 1);
    // The device sleeps while the peer stays open. No local I/O or real wait.
    BOOT.set(Duration::from_secs(20));
    assert!(pool.take_idle().is_none(), "reused after 20s asleep");
}

#[test]
fn fragmented_refusal_prefix_is_preserved_for_the_reply_parser() {
    use std::net::TcpListener;
    for status in ["403 Forbidden", "507 Insufficient Storage"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let pool = Pool::new(
            Config::builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_secs(5)))
                .build(),
        );
        let mut socket = pool.connect(&uri).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.write_all(b"HTTP/1.").unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while socket.prefix.len() != 7 {
            assert!(!socket.refusal_waiting().unwrap());
            assert!(Instant::now() < end);
            std::thread::yield_now();
        }
        assert!(!socket.refusal_waiting().unwrap());
        let rest = format!("1 {status}\r\nContent-Length: 0\r\n\r\n");
        peer.write_all(rest.as_bytes()).unwrap();
        while !socket.refusal_waiting().unwrap() {
            assert!(Instant::now() < end);
            std::thread::yield_now();
        }
        let expected = format!("HTTP/1.{rest}");
        let mut received = vec![0; expected.len()];
        socket.read_exact(&mut received).unwrap();
        assert_eq!(received, expected.as_bytes());
    }
}

const BUFFER: usize = 256 * 1024;
use super::h2;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::net::TcpStream;

enum Stream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, RecordIo<TcpStream>>>),
}
impl Stream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(t) => t,
            Self::Tls(t) => &t.sock.inner,
        }
    }
}
struct StreamIo {
    _registration: Option<Arc<TcpStream>>,
    inner: Stream,
    write_guard: Option<records::WriteGuard>,
}
impl StreamIo {
    fn tcp(&self) -> &TcpStream {
        self.inner.tcp()
    }
    fn set_write_guard_option(&mut self, guard: Option<records::WriteGuard>) {
        self.write_guard = guard.clone();
        if let Stream::Tls(t) = &mut self.inner {
            t.sock.write_guard = guard;
        }
    }
}
impl Read for StreamIo {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match &mut self.inner {
            Stream::Plain(t) => t.read(out),
            Stream::Tls(t) => t.read(out),
        }
    }
}
impl Write for StreamIo {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if let Some(guard) = &self.write_guard {
            guard.check()?;
        }
        let n = match &mut self.inner {
            Stream::Plain(t) => t.write(b),
            Stream::Tls(t) => t.write(b),
        }?;
        if n > 0 {
            self.write_guard = None;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        match &mut self.inner {
            Stream::Plain(t) => t.flush(),
            Stream::Tls(t) => t.flush(),
        }
    }
}
type Io = io::BufReader<StreamIo>;
pub(super) enum Route {
    One(Box<Socket>),
    Two(Arc<h2::Session>),
}

// These clocks, unlike std::time::Instant on these platforms, include suspend
// but cannot jump when someone sets the time. Without one, don't reuse sockets.
pub(super) fn idle_time() -> Option<Duration> {
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        use rustix::time::{ClockId, clock_gettime};
        #[cfg(target_vendor = "apple")]
        let clock = ClockId::Monotonic;
        #[cfg(not(target_vendor = "apple"))]
        let clock = ClockId::Boottime;
        clock_gettime(clock).try_into().ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        None
    }
}

pub(super) struct Pool {
    pub config: Config,
    pub stop: Option<Arc<crate::TransportInterrupt>>,
    h2: Mutex<Option<Arc<h2::Session>>>,
    tls: Arc<ClientConfig>,
    mtls: Option<(crate::MtlsClientIdentity, Arc<ClientConfig>)>,
    idle: Mutex<Vec<(Duration, Io)>>,
    idle_now: fn() -> Option<Duration>,
}

fn clean(io: &mut Io) -> bool {
    if !io.buffer().is_empty() {
        return false;
    }
    if let Stream::Tls(t) = &mut io.get_mut().inner
        && (!t.sock.at_boundary()
            || !t
                .conn
                .process_new_packets()
                .is_ok_and(|s| s.plaintext_bytes_to_read() == 0 && !s.peer_has_closed()))
    {
        return false;
    }
    let tcp = io.get_ref().tcp();
    if tcp.set_nonblocking(true).is_err() {
        return false;
    }
    let clear = tcp
        .peek(&mut [0])
        .is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock);
    tcp.set_nonblocking(false).is_ok() && clear
}

impl Pool {
    pub fn new(config: Config) -> Self {
        Self::with_mtls(config, crate::MtlsClientIdentity::embedded())
            .expect("valid embedded mTLS client identity")
    }

    pub fn with_mtls(
        config: Config,
        mtls_identity: Option<crate::MtlsClientIdentity>,
    ) -> crate::RemoteResult<Self> {
        let mut roots = RootCertStore::empty();
        match config.tls_config().root_certs() {
            ureq::tls::RootCerts::Specific(certs) => {
                roots.add_parsable_certificates(certs.iter().map(|c| c.der().into()));
            }
            ureq::tls::RootCerts::WebPki => {
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
            }
            _ => {}
        }
        if let Some(id) = &mtls_identity
            && !id.extra_roots.is_empty()
        {
            roots.add_parsable_certificates(id.extra_roots.iter().cloned());
        }
        let mut tls = ClientConfig::builder()
            .with_root_certificates(roots.clone())
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

        let mtls = match mtls_identity {
            Some(id) => {
                let mut client_cfg = ClientConfig::builder()
                    .with_root_certificates(roots)
                    .with_client_auth_cert(id.certs.clone(), id.key.clone_key())
                    .map_err(|_| {
                        crate::RemoteError::BadRequest(
                            "mTLS client certificate does not match private key".into(),
                        )
                    })?;
                client_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
                Some((id, Arc::new(client_cfg)))
            }
            None => None,
        };

        Ok(Self {
            config,
            stop: None,
            tls: Arc::new(tls),
            mtls,
            h2: Mutex::default(),
            idle: Mutex::default(),
            idle_now: idle_time,
        })
    }

    pub fn mtls_identity(&self) -> Option<crate::MtlsClientIdentity> {
        self.mtls.as_ref().map(|(id, _)| id.clone())
    }

    fn tls_for_uri(&self, uri: &Uri) -> (Arc<ClientConfig>, Option<Arc<ClientConfig>>) {
        if let Some((id, mtls_cfg)) = &self.mtls
            && id.matches_uri(uri)
        {
            let fallback = id.is_unrestricted().then(|| self.tls.clone());
            return (mtls_cfg.clone(), fallback);
        }
        (self.tls.clone(), None)
    }

    fn dial_tcp(&self, uri: &Uri, deadline: Instant) -> Result<(TcpStream, Instant), ureq::Error> {
        let (tcp, connect_deadline) = if let Some(stop) = &self.stop {
            dial::connect(self, uri, deadline, stop.clone())?
        } else {
            let stage = |limit: Option<Duration>, reason| NextTimeout {
                after: limit
                    .unwrap_or(Duration::MAX)
                    .min(deadline.saturating_duration_since(Instant::now()))
                    .into(),
                reason,
                ..Default::default()
            };
            let addrs = DefaultResolver::default().resolve(
                uri,
                &self.config,
                stage(self.config.timeouts().resolve, ureq::Timeout::Resolve),
            )?;
            let connect_deadline = deadline.min(
                Instant::now()
                    + self
                        .config
                        .timeouts()
                        .connect
                        .unwrap_or(Duration::from_secs(30)),
            );
            let tcp = addrs
                .iter()
                .find_map(|a| {
                    TcpStream::connect_timeout(
                        a,
                        connect_deadline.saturating_duration_since(Instant::now()),
                    )
                    .ok()
                })
                .ok_or(ureq::Error::ConnectionFailed)?;
            (tcp, connect_deadline)
        };
        tcp.set_nodelay(true)?;
        let sock = socket2::SockRef::from(&tcp);
        sock.set_recv_buffer_size(BUFFER)?;
        sock.set_send_buffer_size(BUFFER)?;
        Ok((tcp, connect_deadline))
    }

    fn fresh(&self, since: Duration) -> bool {
        (self.idle_now)()
            .and_then(|now| now.checked_sub(since))
            .is_some_and(|age| age < self.config.max_idle_age().min(super::MAX_IDLE_AGE))
    }

    fn take_idle(&self) -> Option<(Duration, Io)> {
        let mut pool = self.idle.lock().unwrap();
        while let Some((since, mut io)) = pool.pop() {
            if self.fresh(since) && clean(&mut io) {
                return Some((since, io));
            }
        }
        None
    }

    #[cfg(test)]
    fn connect(&self, uri: &Uri) -> Result<Socket, ureq::Error> {
        match self.route(uri, false)? {
            Route::One(s) => Ok(*s),
            _ => Err(ureq::Error::ConnectionFailed),
        }
    }
    pub fn route(&self, uri: &Uri, h2c: bool) -> Result<Route, ureq::Error> {
        if let Some(stop) = &self.stop {
            stop.check()?;
        }
        let deadline = Instant::now()
            + self
                .config
                .timeouts()
                .global
                .expect("configured global timeout");
        // Serialize negotiation, not exchanges: racing first streams share the same driver.
        let mut session = self.h2.lock().unwrap();
        let h2c = h2c && uri.scheme_str() == Some("http");
        let multiplex = h2c || uri.scheme_str() == Some("https");
        if multiplex
            && let Some(s) = session.as_ref()
            && s.usable()
        {
            return Ok(Route::Two(s.clone()));
        }
        if !h2c && let Some((since, io)) = self.take_idle() {
            return Ok(Route::One(Box::new(self.socket(
                io,
                Some(since),
                deadline,
                true,
            ))));
        }
        let (tcp, connect_deadline) = self.dial_tcp(uri, deadline)?;
        let mut registration = self
            .stop
            .as_ref()
            .map(|stop| stop.register(&tcp))
            .transpose()?;
        let stream = if multiplex {
            tcp.set_nonblocking(true)?;
            let name = if uri.scheme_str() == Some("https") {
                Some(
                    rustls::pki_types::ServerName::try_from(
                        uri.host().unwrap().trim_matches(['[', ']']).to_owned(),
                    )
                    .map_err(|_| ureq::Error::ConnectionFailed)?,
                )
            } else {
                None
            };
            let (primary_tls, fallback_tls) = self.tls_for_uri(uri);
            let idle = self.config.max_idle_age().min(super::MAX_IDLE_AGE);
            let handshake = |tcp: TcpStream,
                             conn_deadline: Instant,
                             tls_cfg: Arc<ClientConfig>,
                             server_name: Option<rustls::pki_types::ServerName<'static>>| {
                h2::wait(
                    conn_deadline.saturating_duration_since(Instant::now()),
                    async move {
                        let tcp = tokio::net::TcpStream::from_std(tcp)?;
                        if let Some(name) = server_name {
                            let mut stream = tokio_rustls::TlsConnector::from(tls_cfg)
                                .connect(name, RecordIo::new(tcp))
                                .await?;
                            if stream.get_ref().1.alpn_protocol() != Some(b"h2") {
                                let (tcp, conn) = stream.into_inner();
                                let tcp = tcp.try_map(tokio::net::TcpStream::into_std)?;
                                tcp.inner.set_nonblocking(false)?;
                                return Ok(Ok(Stream::Tls(Box::new(StreamOwned::new(conn, tcp)))));
                            }
                            stream.get_mut().0.unrestricted = true;
                            let gate = h2::TlsGate::default();
                            stream.get_mut().0.tls_gate = Some(gate.clone());
                            Ok(Err(
                                h2::Session::start_transport(stream, idle, Some(gate)).await?
                            ))
                        } else {
                            Ok(Err(h2::Session::start(tcp, idle).await?))
                        }
                    },
                )
            };
            let next = match handshake(tcp, connect_deadline, primary_tls, name.clone()) {
                Ok(ok) => ok,
                Err(_err) if fallback_tls.is_some() && name.is_some() => {
                    let fallback = fallback_tls.expect("checked fallback_tls");
                    let (tcp2, connect_deadline2) = self.dial_tcp(uri, deadline)?;
                    registration = self
                        .stop
                        .as_ref()
                        .map(|stop| stop.register(&tcp2))
                        .transpose()?;
                    tcp2.set_nonblocking(true)?;
                    handshake(tcp2, connect_deadline2, fallback, name)?
                }
                Err(err) => return Err(err.into()),
            };
            match next {
                Ok(stream) => stream,
                Err(s) => {
                    if let Some(socket) = registration {
                        let _ = s.registration.set(socket);
                    }
                    *session = Some(s.clone());
                    return Ok(Route::Two(s));
                }
            }
        } else {
            Stream::Plain(tcp)
        };
        Ok(Route::One(Box::new(self.socket(
            io::BufReader::with_capacity(
                BUFFER,
                StreamIo {
                    _registration: registration,
                    inner: stream,
                    write_guard: None,
                },
            ),
            (self.idle_now)(),
            deadline,
            false,
        ))))
    }
    fn socket(
        &self,
        io: Io,
        last_activity: Option<Duration>,
        deadline: Instant,
        reused: bool,
    ) -> Socket {
        Socket {
            io,
            last_activity,
            first_write_guard: None,
            deadline,
            reused,
            idle_now: self.idle_now,
            eof: false,
            prefix: Vec::new(),
            read_timeout: self.config.timeout_per_read(),
            write_timeout: self.config.timeout_per_write(),
        }
    }
    // A checkout isn't a lease: this is the last check before handing any
    // request bytes to the transport. Only a zero-byte *preflight* rejection
    // may redial; errors from either write or the flush must reach the caller.
    pub fn try_send(
        &self,
        mut socket: Socket,
        head: &[u8],
        body: &[u8],
    ) -> io::Result<Option<(Socket, io::Result<()>)>> {
        if socket.reused && !clean(&mut socket.io)
            || socket.last_activity.is_some_and(|since| {
                !self.fresh(since) && (socket.reused || !self.config.max_idle_age().is_zero())
            })
        {
            return Ok(None);
        }
        if socket.reused {
            let Some(since) = socket.last_activity else {
                return Ok(None);
            };
            let stale = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let guard = records::WriteGuard {
                since,
                idle: self.config.max_idle_age().min(super::MAX_IDLE_AGE),
                now: socket.idle_now,
                stale,
            };
            socket.first_write_guard = Some(guard.clone());
            socket.io.get_mut().set_write_guard_option(Some(guard));
        }
        if let Err(error) = socket.write_all(head) {
            if socket
                .first_write_guard
                .as_ref()
                .is_some_and(|guard| guard.stale.load(std::sync::atomic::Ordering::Acquire))
            {
                return Ok(None);
            }
            return Err(error);
        }
        socket.first_write_guard = None;
        // A peer may already have flushed a refusal and closed its read side.
        // Keep the socket to validate that reply, never to retry this write.
        let sent = (|| {
            for (i, chunk) in body.chunks(BUFFER).enumerate() {
                if i > 0 && socket.refusal_waiting()? {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                socket.write_all(chunk)?;
            }
            socket.io.get_mut().flush()
        })();
        Ok(Some((socket, sent)))
    }
    pub fn recycle(&self, mut socket: Socket) {
        let Some(since) = socket.last_activity else {
            return;
        };
        if socket.eof || !self.fresh(since) || !clean(&mut socket.io) {
            return;
        }
        let mut pool = self.idle.lock().unwrap();
        if pool.len() < self.config.max_idle_connections_per_host() {
            pool.push((since, socket.io));
        }
    }
}

pub(super) struct Socket {
    io: Io,
    last_activity: Option<Duration>,
    first_write_guard: Option<records::WriteGuard>,
    idle_now: fn() -> Option<Duration>,
    eof: bool,
    prefix: Vec<u8>,
    deadline: Instant,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    reused: bool,
}
impl Socket {
    // Save the first status prefix across probes, including partial reads. The
    // ordinary reply parser sees those bytes again and validates the full reply.
    fn refusal_waiting(&mut self) -> io::Result<bool> {
        const N: usize = b"HTTP/1.1 4".len();
        if self.prefix.len() < N {
            self.io.get_ref().tcp().set_nonblocking(true)?;
            let result = self.io.fill_buf().map(|buf| {
                let n = buf.len().min(N - self.prefix.len());
                self.prefix.extend_from_slice(&buf[..n]);
                n
            });
            self.io.get_ref().tcp().set_nonblocking(false)?;
            match result {
                Ok(n) => self.io.consume(n),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                Err(e) => return Err(e),
            }
        }
        Ok(matches!(
            self.prefix.as_slice(),
            b"HTTP/1.1 4" | b"HTTP/1.1 5"
        ))
    }
    fn budget(&self, limit: Option<Duration>) -> io::Result<Duration> {
        let left = self
            .deadline
            .saturating_duration_since(Instant::now())
            .min(limit.unwrap_or(Duration::MAX));
        if left.is_zero() {
            Err(io::ErrorKind::TimedOut.into())
        } else {
            Ok(left)
        }
    }
    pub fn within<T>(&mut self, budget: Duration, f: impl FnOnce(&mut Socket) -> T) -> T {
        let prev = self.deadline;
        self.deadline = prev.min(Instant::now().checked_add(budget).unwrap_or(prev));
        let r = f(self);
        self.deadline = prev;
        r
    }
    pub fn peer_eof(&mut self) -> bool {
        let read = self.read_timeout.unwrap_or(Duration::MAX);
        self.within(read.min(Duration::from_secs(1)), |s| {
            io::copy(s, &mut io::sink()).is_ok()
        })
    }
}
impl BufRead for Socket {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if !self.prefix.is_empty() {
            return Ok(&self.prefix);
        }
        if !self.eof && self.io.buffer().is_empty() {
            self.io
                .get_ref()
                .tcp()
                .set_read_timeout(Some(self.budget(self.read_timeout)?))?;
            self.eof = self.io.fill_buf()?.is_empty();
            if !self.eof {
                self.last_activity = (self.idle_now)();
            }
        }
        Ok(self.io.buffer())
    }
    fn consume(&mut self, n: usize) {
        if self.prefix.is_empty() {
            self.io.consume(n);
        } else {
            self.prefix.drain(..n);
        }
    }
}
impl Read for Socket {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let n = self.fill_buf()?.read(out)?;
        self.consume(n);
        Ok(n)
    }
}
impl Write for Socket {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        self.io
            .get_ref()
            .tcp()
            .set_write_timeout(Some(self.budget(self.write_timeout)?))?;
        if let Some(guard) = &self.first_write_guard {
            guard.check()?;
        }
        let n = self.io.get_mut().write(&src[..src.len().min(BUFFER)])?;
        if n > 0 {
            self.first_write_guard = None;
            self.last_activity = (self.idle_now)();
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
