//! Run with SSYNC_SERVER_BIN pointing at a locally built real server.
use ssync_net::{HttpRemote, Remote};
use std::{
    io::{BufRead, BufReader, copy},
    net::{Shutdown, TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Peer(Child);
impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn gate(ops: bool) {
    const TOKEN: &str = "local-phase-three-disposable-test-token";
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(std::env::var_os("SSYNC_SERVER_BIN").expect("set SSYNC_SERVER_BIN"));
    if ops {
        cmd.arg("--ops-stats");
    }
    let mut peer = Peer(
        cmd.arg("--data-dir")
            .arg(dir.path())
            .args(["--listen", "127.0.0.1:0"])
            .env("SSYNC_TOKENS", TOKEN)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(peer.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let address = line
        .trim()
        .strip_prefix("listening on ")
        .unwrap()
        .to_owned();
    let direct_url = format!("http://{address}");
    // Accept exactly one connection: a second transport cannot wake the poll.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        let (mut down, _) = listener.accept().unwrap();
        drop(listener);
        let mut up = TcpStream::connect(address).unwrap();
        let mut input = down.try_clone().unwrap();
        let mut output = up.try_clone().unwrap();
        thread::spawn(move || {
            let _ = copy(&mut input, &mut output);
            let _ = output.shutdown(Shutdown::Write);
        });
        let _ = copy(&mut up, &mut down);
        let _ = down.shutdown(Shutdown::Write);
    });
    let remote = HttpRemote::new(&url, TOKEN).unwrap().with_h2c(true);
    remote.create_vault(b"header").unwrap();
    let reader = remote.clone();
    let poll = thread::spawn(move || reader.wait_log(0, 10));
    let end = Instant::now() + Duration::from_secs(5);
    while remote.stats().unwrap().waiting_polls != Some(1) {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(remote.append_log(&[1; 16], b"record", None).unwrap(), 1);
    assert_eq!(poll.join().unwrap().unwrap(), 1);
    let health = remote.health().unwrap();
    let stats = remote.stats().unwrap();
    let id = *blake3::hash(b"blob").as_bytes();
    let put = remote.put_blobs_batch(&[(id, b"blob")]);
    let fetch = remote.fetch_blobs_batch(&[id]);
    eprintln!(
        "single-connection multiplex passed; health revision={:?}, stats revision={:?}, ops={}, batch put={:?}, fetch succeeded={}",
        health.protocol_revision,
        stats.protocol_revision,
        stats.ops.is_some(),
        put,
        fetch.is_ok()
    );
    assert_eq!(health.protocol_revision, Some(3));
    assert_eq!(stats.protocol_revision, Some(3));
    assert!(health.has_capability("fetch_batch"));
    assert_eq!(stats.ops.is_some(), ops);
    assert_eq!(put.unwrap().created, 1);
    assert_eq!(fetch.unwrap().items[0].bytes.as_deref(), Some(&b"blob"[..]));

    assert!(stats.has_capability("blob_16m_framed"));
    let blob = vec![42; (16 << 20) + 46];
    let id = *blake3::hash(&blob).as_bytes();
    remote.put_blob(&id, &blob).unwrap();
    assert_eq!(remote.get_blob(&id).unwrap().as_slice(), blob.as_slice());
    let fresh = HttpRemote::new(&direct_url, TOKEN).unwrap().with_h2c(true);
    assert_eq!(fresh.get_blob(&id).unwrap().as_slice(), blob.as_slice());
    eprintln!(
        "framed blob: pre-negotiated and fresh H2C readers returned {} exact bytes",
        blob.len()
    );
}

#[test]
#[ignore = "requires SSYNC_SERVER_BIN with the phase 3 routes"]
fn real_server_ops_off() {
    gate(false);
}
#[test]
#[ignore = "requires SSYNC_SERVER_BIN with the phase 3 routes"]
fn real_server_ops_on() {
    gate(true);
}
