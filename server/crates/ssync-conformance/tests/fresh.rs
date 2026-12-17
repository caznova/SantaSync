#![forbid(unsafe_code)]
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

#[test]
fn nonempty_fresh_preflight_never_sends_even_an_unauthorized_write() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let mut seen = Vec::new();
            while let Ok((mut stream, _)) = listener.accept() {
                if done.load(Ordering::Acquire) { break; }
                let mut reader = BufReader::new(&stream);
                let mut first = String::new(); reader.read_line(&mut first).unwrap();
                for line in reader.lines() { if line.unwrap().is_empty() { break; } }
                let path = first.split_whitespace().nth(1).unwrap();
                let (status, media, extra, body) = match path {
                    "/v1/stats" => (200, "application/json", "", r#"{"blob_count":1,"blob_bytes":1,"vault_initialized":false,"log_head":0,"log_bytes":0}"#),
                    "/v1/vault" => (404,"application/json","",r#"{"error":{"code":"not_found","message":"missing"}}"#),
                    "/v1/log/head" => (200, "application/json", "", r#"{"seq":0}"#),
                    "/v1/log" => (200,"application/vnd.ssync.log-frames","X-SSync-Head-Seq: 0\r\n",""),
                    _ => (404,"application/json","",r#"{"error":{"code":"not_found","message":"missing"}}"#),
                };
                write!(stream, "HTTP/1.1 {status} response\r\nContent-Type: {media}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
                seen.push(first);
            }
            seen
        });
        let out = Command::new(env!("CARGO_BIN_EXE_ssync-conformance"))
            .args([
                "--url",
                &format!("http://{addr}"),
                "--token",
                &"x".repeat(32),
                "--fresh",
            ])
            .output()
            .unwrap();
        done.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let seen = worker.join().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("FAIL fresh.stats.blob_count_zero"));
        assert!(!seen.is_empty() && seen.iter().all(|line| line.starts_with("GET ")));
    });
}
