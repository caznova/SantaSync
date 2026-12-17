//! The same small request corpus, not two sets of expectations for the same API.
//! Set SSYNC_SERVER_BIN to a release ssync-server to include the disk-backed peer.
use serde_json::Value;
use ssync_net::{HttpRemote, Remote, RemoteError};
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    process::{Child, Command, Stdio},
    time::Duration,
};

#[path = "parity/refusals.rs"]
mod refusals;

struct Peer(Child);
impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        self.0.wait().unwrap();
    }
}

fn suite(addr: SocketAddr) {
    assert!(addr.ip().is_loopback());
    let call =
        |method: &str, path: &str, headers: &str, body: &str, status: u16, error: Option<&str>| {
            let mut conn = TcpStream::connect(addr).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            write!(
            conn,
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{headers}\r\n{body}"
        )
        .unwrap();
            let mut r = BufReader::new(conn);
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            assert_eq!(
                line.split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse::<u16>()
                    .unwrap(),
                status,
                "{method} {path}"
            );
            let mut length = None;
            loop {
                line.clear();
                assert_ne!(r.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    length = Some(v.trim().parse::<usize>().unwrap());
                }
            }
            let mut bytes = Vec::new();
            r.take(65536).read_to_end(&mut bytes).unwrap();
            if method == "HEAD" {
                assert!(bytes.is_empty(), "HEAD {path} returned a body");
            }
            if let Some(code) = error {
                assert_eq!(
                    serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
                    code
                );
            }
            if method == "PUT" && status < 300 {
                assert_eq!(length, Some(0));
                assert!(bytes.is_empty());
            }
        };
    let auth = format!("Authorization: Bearer {TEST_TOKEN}\r\n");
    call(
        "GET",
        "/v1/stats",
        &format!("Authorization: bearer {TEST_TOKEN}\r\n"),
        "",
        200,
        None,
    );
    call(
        "GET",
        "/v1/stats",
        &auth.repeat(2),
        "",
        401,
        Some("unauthorized"),
    );
    call(
        "GET",
        "/v1/stats",
        "Content-Encoding: gzip\r\n",
        "",
        401,
        Some("unauthorized"),
    );
    for (path, status) in [
        ("/v1/health", 200),
        ("/v1/stats", 200),
        ("/v1/log/head", 200),
        ("/v1/log", 200),
        ("/v1/log/wait?after=0&timeout_s=0", 200),
        ("/v1/vault", 404),
        ("/v1/blobs/missing", 400),
        ("/v1/blobs/", 404),
    ] {
        call("HEAD", path, &auth, "", status, None);
    }
    call("HEAD", "/v1/health", "", "", 401, None);
    call(
        "GET",
        "/v1/blobs/missing",
        &auth,
        "",
        400,
        Some("bad_request"),
    );
    call(
        "DELETE",
        "/v1/blobs/missing",
        &auth,
        "",
        404,
        Some("not_found"),
    );
    call("GET", "/v1/blobs/", &auth, "", 404, Some("not_found"));
    for labels in [
        "X-SSync-Device: invalid label\r\n",
        "X-SSync-Device: a\r\nX-SSync-Device: b\r\n",
    ] {
        call("GET", "/v1/health", labels, "", 400, Some("bad_request"));
    }
    for (method, path) in [
        ("PUT", "/v1/vault"),
        ("POST", "/v1/log"),
        ("PUT", "/v1/blobs/not-an-id"),
    ] {
        call(method, path, &auth, "", 411, Some("length_required"));
    }
    // There is no upload endpoint here for the length requirement to apply to.
    call(
        "PUT",
        "/unused-prefix/v1/vault",
        &auth,
        "",
        404,
        Some("not_found"),
    );
    for (body, status, code) in [
        ("[[]]", 400, Some("bad_request")),
        (r#"{"ids":[],"future":[]}"#, 200, None),
    ] {
        call(
            "POST",
            "/v1/blobs/missing",
            &format!("{auth}Content-Length: {}\r\n", body.len()),
            body,
            status,
            code,
        );
    }
    let path = format!("/v1/blobs/{}", blake3::hash(b"abc").to_hex());
    for status in [201, 200] {
        call(
            "PUT",
            &path,
            &format!("{auth}Content-Length: 3\r\n"),
            "abc",
            status,
            None,
        );
    }
    for (range, status) in [
        ("BYTES=0-0", 206),
        ("bytes=0-18446744073709551616", 206),
        ("bytes=0-1,", 416),
        ("bytes=0-1,3-2", 200),
    ] {
        call(
            "GET",
            &path,
            &format!("{auth}Range: {range}\r\n"),
            "",
            status,
            (status == 416).then_some("range_not_satisfiable"),
        );
    }
    call(
        "GET",
        &path,
        &format!("{auth}Range: bytes=0-0\r\nRange: bytes=0-1\r\n"),
        "",
        416,
        Some("range_not_satisfiable"),
    );
    call(
        "PUT",
        "/v1/vault",
        &format!("{auth}Content-Length: 1\r\nIf-None-Match: *\r\n"),
        "h",
        201,
        None,
    );
    call(
        "PUT",
        "/v1/vault",
        &format!(
            "{auth}Content-Length: 1\r\nIf-Match: \"{}\"\r\n",
            blake3::hash(b"h").to_hex()
        ),
        "j",
        200,
        None,
    );
}

#[test]
fn in_memory_wire_contract() {
    let s = TestServer::start().unwrap();
    suite(s.url().strip_prefix("http://").unwrap().parse().unwrap());
}
#[test]
fn release_server_wire_contract() {
    with_release(|addr, _| suite(addr));
}

#[test]
fn release_server_rate_limit_is_typed_and_preserves_retry_after() {
    let Some(binary) = std::env::var_os("SSYNC_SERVER_BIN") else {
        eprintln!("set SSYNC_SERVER_BIN to exercise the release server");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ops = dir.path().join("ops.toml");
    std::fs::write(
        &ops,
        "[limits]\nrequests_per_second = 1\nrequest_burst = 1\nglobal_requests_per_second = 10\nglobal_request_burst = 10\nauth_denials_per_second = 10\nauth_denial_burst = 10\nuploads_per_credential = 1\nuploads_global = 1\n",
    )
    .unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let mut child = Peer(
        Command::new(binary)
            .arg("--data-dir")
            .arg(data)
            .args([
                "--listen",
                "127.0.0.1:0",
                "--enable-limits",
                "--ops-config-file",
            ])
            .arg(ops)
            .env("SSYNC_TOKENS", TEST_TOKEN)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr: SocketAddr = line
        .trim()
        .strip_prefix("listening on ")
        .unwrap_or_else(|| panic!("unexpected server startup output: {}", line.trim()))
        .parse()
        .unwrap_or_else(|_| panic!("invalid loopback listener address: {}", line.trim()));
    assert!(addr.ip().is_loopback());
    let remote = HttpRemote::new(&format!("http://{addr}"), TEST_TOKEN).unwrap();
    assert!(remote.stats().unwrap().protocol > 0);
    let error = remote.get_vault().unwrap_err();
    assert_eq!(
        error,
        RemoteError::RateLimited {
            code: "rate_limited".into(),
            retry_after: Some(Duration::from_secs(1)),
        }
    );
    eprintln!(
        "sanitized release result: method=GET /v1/vault status=429 error=rate_limited retry-after=1 client=RemoteError::RateLimited; credentials/body omitted"
    );
}

fn with_release(check: impl FnOnce(SocketAddr, u32)) {
    let Some(binary) = std::env::var_os("SSYNC_SERVER_BIN") else {
        eprintln!("set SSYNC_SERVER_BIN to exercise the release server");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut p = Peer(
        Command::new(binary)
            .arg("--data-dir")
            .arg(dir.path())
            .args(["--listen", "127.0.0.1:0"])
            .env("SSYNC_TOKENS", TEST_TOKEN)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(p.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    check(
        line.trim()
            .strip_prefix("listening on ")
            .unwrap()
            .parse()
            .unwrap(),
        p.0.id(),
    );
}
