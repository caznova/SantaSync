//! Capture HTTP/1.1 as sent on the socket (before any framework decodes a body).
use ssync_net::*;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread,
};

#[test]
fn every_method_uses_identity_bytes_and_known_upload_lengths() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let c = HttpRemote::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        &"x".repeat(32),
    )
    .unwrap();
    let peer = thread::spawn(move || {
        for (method, path, size) in [
            ("GET", "stats", 0),
            ("PUT", "blobs/", MAX_BLOB_BYTES),
            ("GET", "blobs/", 0),
            ("HEAD", "blobs/", 0),
            ("POST", "blobs/missing", 76),
            ("GET", "vault", 0),
            ("PUT", "vault", 1),
            ("PUT", "vault", 2),
            ("POST", "log", MAX_RECORD_BYTES),
            ("GET", "log?", 0),
            ("GET", "log/head", 0),
            ("GET", "log/wait?", 0),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut r = BufReader::new(&mut stream);
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            assert!(line.starts_with(&format!("{method} /v1/{path}")), "{line}");
            let mut length = None;
            loop {
                line.clear();
                assert_ne!(r.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                assert!(!name.eq_ignore_ascii_case("Transfer-Encoding"));
                assert!(!name.eq_ignore_ascii_case("Content-Encoding"));
                if name.eq_ignore_ascii_case("Content-Length") {
                    assert!(
                        length
                            .replace(value.trim().parse::<usize>().unwrap())
                            .is_none()
                    );
                }
            }
            assert_eq!(length.unwrap_or(0), size);
            assert_eq!(
                io::copy(&mut r.take(size as u64), &mut io::sink()).unwrap(),
                size as u64
            );
            let msg = br#"{"error":{"code":"unauthorized","message":"test"}}"#;
            write!(stream, "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", msg.len()).unwrap();
            if method != "HEAD" {
                stream.write_all(msg).unwrap();
            }
        }
    });
    let blob = vec![42; MAX_BLOB_BYTES];
    let id = blake3::hash(&blob);
    for result in [
        c.stats().map(drop),
        c.put_blob(id.as_bytes(), &blob).map(drop),
        c.get_blob(id.as_bytes()).map(drop),
        c.has_blob(id.as_bytes()).map(drop),
        c.missing_blobs(&[*id.as_bytes()]).map(drop),
        c.get_vault().map(drop),
        c.create_vault(b"h"),
        c.replace_vault(b"hh", id.to_hex().as_str()),
        c.append_log(&[0; 16], &vec![3; MAX_RECORD_BYTES], None)
            .map(drop),
        c.read_log(0, 1, 1).map(drop),
        c.log_head().map(drop),
        c.wait_log(0, 0).map(drop),
    ] {
        assert_eq!(result, Err(RemoteError::Unauthorized));
    }
    peer.join().unwrap();
}
