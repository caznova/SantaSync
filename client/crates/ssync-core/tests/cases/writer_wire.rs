//! Exact-peer, loopback HTTP wire gate. Counts client->server TCP payload bytes,
//! including HTTP lines/headers, probes, log publication, and blob bodies.
use super::adaptive_writer::{Generated, info, send};
use super::parity::{Progress, req};
use super::*;
use ssync_core::{ByteSource, CancelToken, ConflictPolicy, TransferState};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};
struct Peer(Child);
impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
struct Tap {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Drop for Tap {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(w) = self.worker.take() {
            w.join().unwrap();
        }
    }
}

#[test]
#[ignore = "requires SSYNC_SERVER_BIN pinned server; 800 MiB real HTTP wire gate"]
fn ordinary_upload_real_wire_one_percent() {
    real_wire(false);
}

#[test]
#[ignore = "requires SSYNC_SERVER_BIN pinned server; 800 MiB durable HTTP wire gate"]
fn queued_upload_real_wire_one_percent() {
    real_wire(true);
}

fn real_wire(durable: bool) {
    const TOKEN: &str = "local-writer2-disposable-fixture-token-0123456789";
    // macOS control socket path must remain short.
    let server_dir = tempfile::Builder::new()
        .prefix("wr2-")
        .tempdir_in("/tmp")
        .unwrap();
    let mut cmd = Command::new(std::env::var_os("SSYNC_SERVER_BIN").expect("set SSYNC_SERVER_BIN"));
    let mut peer = Peer(
        cmd.arg("--data-dir")
            .arg(server_dir.path())
            .args(["--listen", "127.0.0.1:0", "--enable-limits"])
            .env("SSYNC_TOKENS", TOKEN)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(peer.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line
        .trim()
        .strip_prefix("listening on ")
        .expect("server ready")
        .to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let counter = Arc::new(AtomicU64::new(0));
    let bytes = counter.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let _tap = Tap {
        stop,
        worker: Some(thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let (mut client, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("tap: {e}"),
                };
                client.set_nonblocking(false).unwrap();
                let mut server = TcpStream::connect(&addr).unwrap();
                let mut input = client.try_clone().unwrap();
                let mut output = server.try_clone().unwrap();
                let bytes = bytes.clone();
                thread::spawn(move || {
                    let mut buf = [0; 65536];
                    while let Ok(n) = input.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        // Count before forwarding: response cannot race the count.
                        bytes.fetch_add(n as u64, Ordering::Relaxed);
                        if let Err(e) = output.write_all(&buf[..n]) {
                            eprintln!("tap upload error: {e}");
                            break;
                        }
                    }
                    let _ = output.shutdown(Shutdown::Write);
                });
                thread::spawn(move || {
                    if let Err(e) = std::io::copy(&mut server, &mut client) {
                        eprintln!("tap response error: {e}");
                    }
                    let _ = client.shutdown(Shutdown::Write);
                });
            }
        })),
    };
    let remote = ssync_net::HttpRemote::new(&url, TOKEN).unwrap();
    remote.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let v = Vault::open_with_remote(
        dir.path().join("data").display().to_string(),
        dir.path().join("cache").display().to_string(),
        Box::new(remote),
    )
    .unwrap();
    v.configure(url, TOKEN.into(), "writer-wire".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v.set_writer_options(ssync_core::WriterOptions {
        compression: false,
        delta: true,
    })
    .unwrap();
    let chunk = 8 << 20;
    let chunks = std::env::var("SSYNC_WRITER_WIRE_CHUNKS")
        .map_or(100u64, |value| value.parse().expect("chunk count"));
    assert!((100..=6400).contains(&chunks) && chunks.is_multiple_of(100));
    let changed_chunks = chunks / 100;
    let mut source = Generated {
        size: chunks * chunk,
        edit_chunks: 0,
        chunk,
    };
    let upload = |source: &Generated| {
        if !durable {
            return send(&v, "wire.bin", source);
        }
        let request = req("wire.bin", source.size as usize, ConflictPolicy::Overwrite);
        let job = v.transfer_enqueue(request).unwrap();
        let done = v
            .transfer_run(job, source, &Progress(|_, _| {}), &CancelToken::new())
            .unwrap();
        assert_eq!(done.state, TransferState::Done, "{done:?}");
        done.node_id
    };
    let initial = counter.load(Ordering::Relaxed);
    let id = upload(&source);
    let original = info(&v, &id);
    assert_eq!(original.chunk_size, chunk as u32);
    let before = counter.load(Ordering::Relaxed);
    let initial_wire = before - initial;
    assert!(initial_wire >= source.size);
    source.edit_chunks = changed_chunks;
    assert_eq!(upload(&source), id);
    let wire = counter.load(Ordering::Relaxed) - before;
    assert!(wire * 100 < source.size * 2, "{wire}");
    let changed = info(&v, &id);
    assert_eq!(changed.key_slots.len(), 1);
    for i in 0..chunks {
        assert_eq!(
            original.chunk_id(i) == changed.chunk_id(i),
            i >= changed_chunks
        );
    }
    // Verify every plaintext byte on an ordinary reader, not just edited ranges.
    let reader = v.open_file(id).unwrap();
    for i in 0..chunks {
        assert_eq!(
            reader.read(i * chunk, chunk as u32).unwrap(),
            source.read(i * chunk, chunk as u32).unwrap()
        );
    }
    println!(
        "REAL_HTTP durable={durable} source_bytes={} changed_bytes={} initial_TCP_bytes={initial_wire} overwrite_TCP_bytes={} reused_chunks={}/{chunks} upload_ratio={:.6}% restored_bytes={} limits=enabled",
        source.size,
        changed_chunks * chunk,
        wire,
        chunks - changed_chunks,
        wire as f64 / source.size as f64 * 100.0,
        source.size,
    );
}
