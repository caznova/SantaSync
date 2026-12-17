#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "../src/client.rs"]
mod client;
#[allow(dead_code)]
#[path = "../src/wire.rs"]
mod wire;

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
};

#[test]
fn forbidden_metadata_is_not_an_empty_put_success() {
    use ureq::http::HeaderMap;
    for (field, value) in [("content-encoding", "br"), ("trailer", "digest")] {
        let mut headers = HeaderMap::new();
        headers.insert("content-length", "0".parse().unwrap());
        headers.insert(field, value.parse().unwrap());
        let reply = client::Reply {
            status: 201,
            headers,
            body: Vec::new(),
        };
        assert!(
            reply.validate_envelope("PUT").is_err(),
            "accepted {field}: {value}"
        );
    }
}

#[test]
fn json_reply_requires_exactly_one_media_type_field() {
    let mut headers = ureq::http::HeaderMap::new();
    headers.append("content-type", "application/json".parse().unwrap());
    headers.append("content-type", "text/plain".parse().unwrap());
    let reply = client::Reply {
        status: 412,
        headers,
        body: br#"{"error":{"code":"precondition_failed","message":"no"}}"#.to_vec(),
    };
    assert!(reply.validate_envelope("PUT").is_err());
}

#[test]
fn put_reply_etag_must_describe_the_bytes_sent() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            reader.read_exact(&mut [0; 3]).unwrap();
            write!(socket, "HTTP/1.1 201 Created\r\nContent-Length: 0\r\nETag: \"{}\"\r\nConnection: close\r\n\r\n", wire::blob_id(b"xyz")).unwrap();
        });
        let c = client::Client::new(&origin, "t".repeat(32)).unwrap();
        let path = format!("/blobs/{}", wire::blob_id(b"abc"));
        assert!(
            c.upload("PUT", &path, &[], client::OCTETS, b"abc").is_err(),
            "accepted ETag of a different payload"
        );
    });
}

#[test]
fn nonempty_blob_created_is_not_conforming_success() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            reader.read_exact(&mut [0; 3]).unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 201 Created\r\nContent-Length: 4\r\nConnection: close\r\n\r\noops",
                )
                .unwrap();
        });
        let c = client::Client::new(&origin, "t".repeat(32)).unwrap();
        let path = format!("/blobs/{}", wire::blob_id(b"abc"));
        let result = c
            .upload("PUT", &path, &[], client::OCTETS, b"abc")
            .and_then(|r| r.status(201)); // blob.put.new.201's check
        assert!(
            result.is_err(),
            "accepted 201 Created with a four-byte body"
        );
    });
}
