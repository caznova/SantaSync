use ssync_net::{HttpRemote, Remote};
use std::{
    io::{Read, Write},
    net::TcpListener,
    thread,
};

#[allow(clippy::unused_io_amount)] // a single read() is enough for these toy requests
fn stats(extra: &str) -> ssync_net::ServerStats {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = HttpRemote::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        &"x".repeat(32),
    )
    .unwrap();
    let body = format!(
        r#"{{"protocol":1,"server_version":"test","vault_initialized":true,"blob_count":1,"blob_bytes":2,"log_head":3,"log_bytes":4{extra}}}"#
    );
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0; 4096];
        stream.read(&mut buf).unwrap();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    let result = client.stats().unwrap();
    peer.join().unwrap();
    result
}

#[test]
fn optional_storage_fields_support_old_and_new_servers() {
    let old = stats("");
    assert_eq!(old.disk_free_bytes, None);
    assert_eq!(old.last_scrub_ms, None);
    let new = stats(
        r#", "disk_free_bytes":10,"disk_total_bytes":20,"disk_warning":true,"last_scrub_ms":123,"scrub_corrupt_count":2"#,
    );
    assert_eq!(new.disk_free_bytes, Some(10));
    assert_eq!(new.disk_total_bytes, Some(20));
    assert_eq!(new.disk_warning, Some(true));
    assert_eq!(new.last_scrub_ms, Some(123));
    assert_eq!(new.scrub_corrupt_count, Some(2));
}

#[test]
fn quota_fields_are_optional() {
    let old = stats("");
    assert_eq!(old.quota_bytes, None);
    assert_eq!(old.used_bytes, None);
    let new = stats(r#", "quota_bytes":1000,"used_bytes":400"#);
    assert_eq!(new.quota_bytes, Some(1000));
    assert_eq!(new.used_bytes, Some(400));
}
