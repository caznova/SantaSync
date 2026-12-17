use super::*;
use http_body_util::{BodyExt, Full};
use hyper::{Response, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo};

#[test]
fn response_header_budget_starts_after_flow_controlled_upload() {
    let budget = Duration::from_secs(5);
    let session = wait(budget, async move {
        let (client, server) = tokio::io::duplex(65536);
        tokio::spawn(async move {
            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .initial_stream_window_size(16384)
                .serve_connection(
                    TokioIo::new(server),
                    service_fn(|req: Request<hyper::body::Incoming>| async move {
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        let body = req.into_body().collect().await?.to_bytes();
                        assert_eq!(body.len(), 1 << 18);
                        Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                    }),
                )
                .await;
        });
        Session::start(client, budget).await
    })
    .unwrap();
    let body = vec![1; 1 << 18];
    let req = Request::post("https://example.test/")
        .body(body.as_slice())
        .unwrap();
    let mut reply = session
        .exchange(&req, Duration::from_millis(300), budget, budget)
        .unwrap()
        .unwrap();
    let mut bytes = Vec::new();
    reply.body_mut().read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"ok");
}

#[test]
fn response_budget_excludes_final_data_waiting_on_the_socket() {
    let budget = Duration::from_secs(5);
    let session = wait(budget, async move {
        // Enough stream credit to enqueue the complete request, but not enough
        // socket capacity to write it until the driver resumes on the peer.
        let (client, peer) = tokio::io::duplex(256);
        tokio::spawn(async move {
            let mut conn = h2::server::handshake(peer).await.unwrap();
            let (req, mut tx) = conn.accept().await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(600)).await;
            tokio::spawn(async move { while conn.accept().await.is_some() {} });
            let mut body = req.into_body();
            let mut size = 0;
            while let Some(data) = body.data().await {
                size += data.unwrap().len();
            }
            assert_eq!(size, 8192);
            tx.send_response(
                Response::builder()
                    .header("content-length", "0")
                    .body(())
                    .unwrap(),
                true,
            )
            .unwrap();
        });
        Session::start(client, budget).await
    })
    .unwrap();
    let body = [7; 8192];
    let req = Request::post("https://example.test/")
        .body(body.as_slice())
        .unwrap();
    assert!(
        session
            .exchange(&req, Duration::from_millis(300), budget, budget)
            .unwrap()
            .is_some()
    );
}

#[test]
fn pending_first_write_rechecks_idle_age() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    wait(Duration::from_secs(5), async {
        let (client, mut peer) = tokio::io::duplex(24);
        let writes = Arc::new(Mutex::new(wire::Writes::default()));
        let mut io = wire::Wire::new(client, writes.clone(), None);
        io.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await?;
        let stale = Arc::new(AtomicBool::new(false));
        let _receipt = writes.lock().unwrap().register(
            1,
            Some((
                super::super::socket::idle_time().unwrap(),
                Duration::from_secs(30),
            )),
            stale.clone(),
        );
        let head = [0, 0, 0, 1, 5, 0, 0, 0, 1];
        assert!(
            tokio::time::timeout(Duration::from_millis(10), io.write(&head))
                .await
                .is_err()
        );
        // Model expiry while that write was blocked; no request byte was accepted.
        let _receipt = writes.lock().unwrap().register(
            1,
            Some((Duration::ZERO, Duration::ZERO)),
            stale.clone(),
        );
        peer.read_exact(&mut [0; 24]).await?;
        assert_eq!(
            io.write(&head).await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(stale.load(Ordering::Acquire));
        drop(io);
        assert_eq!(peer.read(&mut [0; 1]).await?, 0);
        Ok(())
    })
    .unwrap();
}

#[test]
fn success_reply_waits_until_request_end_stream_flushes() {
    let budget = Duration::from_secs(5);
    let session = wait(budget, async move {
        let (client, server) = tokio::io::duplex(65536);
        tokio::spawn(async move {
            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .serve_connection(
                    TokioIo::new(server),
                    service_fn(|req: Request<hyper::body::Incoming>| async move {
                        let _ = req.into_body().collect().await?;
                        Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                    }),
                )
                .await;
        });
        Session::start(client, budget).await
    })
    .unwrap();
    let body = vec![9; 1 << 20];
    let req = Request::post("https://example.test/")
        .body(body.as_slice())
        .unwrap();
    let mut reply = session
        .exchange(&req, budget, budget, budget)
        .unwrap()
        .unwrap();
    let mut response = Vec::new();
    reply.body_mut().read_to_end(&mut response).unwrap();
    assert_eq!(response, b"ok");
}

#[test]
fn buffered_reply_does_not_keep_a_stream_active() {
    let budget = Duration::from_secs(5);
    let session = wait(budget, async {
        let (client, server) = tokio::io::duplex(65536);
        tokio::spawn(async move {
            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .serve_connection(
                    TokioIo::new(server),
                    service_fn(|_| async {
                        Ok::<_, std::convert::Infallible>(Response::new(Full::new(
                            Bytes::from_static(b"data"),
                        )))
                    }),
                )
                .await;
        });
        Session::start(client, Duration::from_secs(2)).await
    })
    .unwrap();
    let req = Request::get("https://example.test/").body(&[][..]).unwrap();
    let mut reply = session
        .clone()
        .exchange(&req, budget, budget, budget)
        .unwrap()
        .unwrap();
    // Wait for the driver, but deliberately don't consume the application's body.
    let deadline = Instant::now() + budget;
    while session.sender.num_active_streams() != 0 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    session.activity.lock().unwrap().since = None;
    assert!(
        session
            .clone()
            .exchange(&req, budget, budget, budget)
            .unwrap()
            .is_none()
    );
    let mut bytes = Vec::new();
    reply.body_mut().read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"data");
    drop(reply);
    assert!(!session.usable());
}
