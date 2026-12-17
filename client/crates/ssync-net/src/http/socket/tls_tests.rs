use super::Pool;
use crate::{HttpRemote, Remote};
use rustls::{ServerConfig, ServerConnection, StreamOwned, pki_types::PrivatePkcs8KeyDer};
use std::{
    io::{self, BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use ureq::tls::{Certificate, RootCerts, TlsConfig};

#[path = "q1_framing.rs"]
mod q1_framing;
#[path = "q1_tls.rs"]
mod q1_tls;

#[derive(Clone, Copy, Debug)]
enum Surplus {
    None,
    SameRecord,
    NextRecord,
    PartialRecord,
}

fn request(reader: &mut impl BufRead) -> io::Result<bool> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(false);
        }
        if line == "\r\n" {
            return Ok(true);
        }
    }
}

fn serve_connection(mut stream: StreamOwned<ServerConnection, TcpStream>, surplus: Surplus) {
    loop {
        match request(&mut BufReader::new(&mut stream)) {
            Ok(true) => (),
            Ok(false) => return,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                ) =>
            {
                return;
            }
            Err(e) => panic!("TLS request: {e}"),
        }
        let mut reply = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 9\r\n\r\n{\"seq\":4}".to_vec();
        if matches!(surplus, Surplus::SameRecord) {
            reply.push(b'x');
        }
        stream.conn.writer().write_all(&reply).unwrap();
        if matches!(surplus, Surplus::NextRecord) {
            stream.conn.writer().write_all(b"x").unwrap();
        }
        // Each plaintext write above produces a TLS record; send the complete
        // flight together rather than racing a second TCP write.
        let mut flight = Vec::new();
        while stream.conn.wants_write() {
            stream.conn.write_tls(&mut flight).unwrap();
        }
        if matches!(surplus, Surplus::PartialRecord) {
            flight.push(23);
        }
        stream.sock.write_all(&flight).unwrap();
    }
}

fn tls_pair(addr: std::net::SocketAddr, alpn: &[u8]) -> (HttpRemote, Arc<ServerConfig>) {
    let cert = rcgen::generate_simple_self_signed(vec![addr.ip().to_string()]).unwrap();
    let root = Certificate::from_der(cert.cert.der()).to_owned();
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::new_with_certs(&[root]))
        .build();
    let mut server = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert.der().clone()],
            PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()).into(),
        )
        .unwrap();
    server.alpn_protocols = vec![alpn.to_vec()];
    let timeout = Some(Duration::from_secs(15));
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .tls_config(tls)
        .timeout_global(timeout)
        .timeout_recv_response(timeout)
        .timeout_per_read(timeout)
        .build();
    let mut client = HttpRemote::new(
        &format!("https://{addr}"),
        "loopback-test-token-for-pool-check",
    )
    .unwrap();
    client.pool = Arc::new(Pool::new(config));

    (client, Arc::new(server))
}
fn check_connections(surplus: Surplus, calls: usize) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (client, server) = tls_pair(addr, b"http/1.1");
    let timeout = Some(Duration::from_secs(15));

    thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let mut accepts = 0;
            loop {
                let (tcp, _) = listener.accept().unwrap();
                tcp.set_read_timeout(timeout).unwrap();
                tcp.set_nodelay(true).unwrap();
                // A final empty TCP connection wakes accept after the client is dropped.
                if tcp.peek(&mut [0]).unwrap() == 0 {
                    break;
                }
                accepts += 1;
                let conn = ServerConnection::new(server.clone()).unwrap();
                serve_connection(StreamOwned::new(conn, tcp), surplus);
            }
            accepts
        });
        let start = Instant::now();
        let results: Vec<_> = (0..calls).map(|_| client.log_head()).collect();
        let elapsed = start.elapsed();
        drop(client);
        drop(TcpStream::connect(addr).unwrap());
        let accepts = peer.join().unwrap();
        for result in results {
            assert_eq!(result, Ok(4));
        }
        eprintln!("{calls} loopback TLS calls, {accepts} connections, {elapsed:?}");
        assert_eq!(
            accepts,
            if matches!(surplus, Surplus::None) {
                1
            } else {
                calls
            },
            "{surplus:?}"
        );
    });
}

// A clean checkout still expires before the first write.
#[test]
fn a_checkout_is_not_a_lease_to_send_after_resume() {
    use crate::http::message;
    use std::{cell::Cell, io::Read};
    use ureq::http::{Request, Uri};

    thread_local! { static BOOT: Cell<Duration> = const { Cell::new(Duration::ZERO) }; }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri: Uri = format!("http://{}/v1/health", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let mut pool = Pool::new(
        ureq::Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(60)))
            .max_idle_age(Duration::from_secs(15))
            .build(),
    );
    pool.idle_now = || Some(BOOT.get());
    let old = pool.connect(&uri).unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    pool.recycle(old);
    assert_eq!(pool.idle.lock().unwrap().len(), 1);

    let req = Request::get(&uri).body([].as_slice()).unwrap();
    let head = message::request_head(&req).unwrap();
    let checked_out = pool.connect(&uri).unwrap();
    // Suspension after checkout, before the first request byte. The real peer's
    // 30s timeout has not elapsed, so an open socket is not evidence of freshness.
    BOOT.set(Duration::from_secs(20));
    assert!(
        pool.try_send(checked_out, &head, req.body())
            .unwrap()
            .is_none()
    );
    assert!(
        pool.try_send(pool.connect(&uri).unwrap(), &head, req.body())
            .unwrap()
            .is_some()
    );
    drop(pool);
    let mut received = Vec::new();
    peer.read_to_end(&mut received).unwrap();
    assert!(
        received.is_empty(),
        "{} request bytes on expired socket",
        received.len()
    );
    listener.set_nonblocking(true).unwrap();
    // The client's connect can return before the kernel queues the accepted
    // socket on loopback; poll briefly instead of treating WouldBlock as absence.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let (mut fresh, _) = loop {
        match listener.accept() {
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5))
            }
            other => break other.expect("request must reconnect"),
        }
    };
    fresh.set_nonblocking(false).unwrap();
    fresh.read_to_end(&mut received).unwrap();
    assert_eq!(received, head);
}

#[test]
fn one_handshake_for_100_clean_https_requests() {
    check_connections(Surplus::None, 100);
}

#[test]
fn tls_connections_with_surplus_are_not_reused() {
    for placement in [
        Surplus::SameRecord,
        Surplus::NextRecord,
        Surplus::PartialRecord,
    ] {
        check_connections(placement, 2);
    }
}

#[test]
fn tls_alpn_h2_multiplexes_simultaneous_requests() {
    use hyper::{Response, body::Bytes, service::service_fn};
    use hyper_util::rt::{TokioExecutor, TokioIo};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let (client, server) = tls_pair(listener.local_addr().unwrap(), b"h2");
    let peer = thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                let (tcp, _) = listener.accept().await.unwrap();
                let tls = tokio_rustls::TlsAcceptor::from(server)
                    .accept(tcp)
                    .await
                    .unwrap();
                assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
                let barrier = Arc::new(tokio::sync::Barrier::new(2));
                let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let barrier = barrier.clone();
                    async move {
                        assert_eq!(req.version(), hyper::Version::HTTP_2);
                        barrier.wait().await;
                        Ok::<_, std::convert::Infallible>(
                            Response::builder()
                                .header("content-type", "application/json")
                                .header("content-length", 9)
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    br#"{"seq":4}"#,
                                )))
                                .unwrap(),
                        )
                    }
                });
                hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), service)
                    .await
                    .unwrap();
            })
    });
    thread::scope(|scope| {
        let first = scope.spawn(|| client.log_head());
        assert_eq!(client.log_head(), Ok(4));
        assert_eq!(first.join().unwrap(), Ok(4));
    });
    drop(client);
    peer.join().unwrap();
}
