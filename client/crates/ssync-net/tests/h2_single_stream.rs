use http_body_util::Full;
use hyper::{Response, body::Bytes, server::conn::http2, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo};
use ssync_net::{HttpRemote, Remote};
use std::{convert::Infallible, net::TcpListener, thread, time::Duration};

fn single_stream(pre_negotiated: bool, expected: &[&str]) {
    const STATS: &[u8] = br#"{
        "protocol":1,"protocol_revision":3,"capabilities":["blob_16m_framed"],
        "server_version":"fixture","vault_initialized":true,"blob_count":1,
        "blob_bytes":16777262,"log_head":0,"log_bytes":0
    }"#;
    let blob = Bytes::from(vec![42; (16 << 20) + 46]);
    let id = *blake3::hash(&blob).as_bytes();
    let path = format!("/v1/blobs/{}", hex::encode(id));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (requests, seen) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        drop(listener); // A replacement connection must not mask a leaked stream.
        tcp.set_nonblocking(true).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                let builder = Response::builder();
                let (builder, body) = if req.uri().path() == "/v1/stats" {
                    requests.send("stats").unwrap();
                    (
                        builder.header("content-type", "application/json"),
                        Bytes::from_static(STATS),
                    )
                } else {
                    assert_eq!(req.uri().path(), path);
                    requests.send("blob").unwrap();
                    (
                        builder
                            .header("content-type", "application/octet-stream")
                            .header("etag", format!("\"{}\"", hex::encode(id)))
                            .header("accept-ranges", "bytes"),
                        blob.clone(),
                    )
                };
                std::future::ready(Ok::<_, Infallible>(
                    builder
                        .header("content-length", body.len())
                        .body(Full::new(body))
                        .unwrap(),
                ))
            });
            http2::Builder::new(TokioExecutor::new())
                .max_concurrent_streams(1)
                .serve_connection(
                    TokioIo::new(tokio::net::TcpStream::from_std(tcp).unwrap()),
                    svc,
                )
                .await
                .unwrap();
        });
    });
    let budget = Duration::from_secs(3);
    let remote =
        HttpRemote::with_timeouts(&url, "00000000000000000000000000000000", budget, budget)
            .unwrap()
            .with_h2c(true);
    if pre_negotiated {
        assert!(remote.stats().unwrap().has_capability("blob_16m_framed"));
    }
    // Stream admission uses the global deadline, not the header-read timeout.
    let (done, result) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(remote.get_blob(&id));
    });
    let bytes = result
        .recv_timeout(Duration::from_secs(8))
        .expect("single-stream GET stalled")
        .unwrap();
    assert_eq!(bytes.len(), (16 << 20) + 46);
    assert_eq!(blake3::hash(&bytes).as_bytes(), &id);
    assert_eq!(seen.try_iter().collect::<Vec<_>>(), expected);
    server.join().unwrap();
}

#[test]
fn fresh_reader_releases_stream_before_probe() {
    single_stream(false, &["blob", "stats", "blob"]);
}

#[test]
fn pre_negotiated_reader_fetches_once() {
    single_stream(true, &["stats", "blob"]);
}
