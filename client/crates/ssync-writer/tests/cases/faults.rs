use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use super::{opts, support::*};
use ssync_format::{Hash, Id, blob::WRITER_CHUNK_SIZE, open_record, record::op};
use ssync_net::*;
use ssync_writer::Error;
use tempfile::tempdir;

fn import_calls(r: &MemoryRemote) -> usize {
    [
        CallKind::ReadLog,
        CallKind::HasBlob,
        CallKind::MissingBlobs,
        CallKind::PutBlob,
        CallKind::AppendLog,
    ]
    .into_iter()
    .map(|k| r.call_count(k))
    .sum()
}

#[test]
fn fail_each_remote_call_then_restart_to_same_logical_index() {
    let src = tempdir().unwrap();
    put_files(
        src.path(),
        &[
            ("one/a", b"a"),
            ("two/b", b"b"),
            ("empty", b""),
            ("two/c", b"ccc"),
            ("two/d", b"dddd"),
            ("e", b"eee"),
        ],
    );
    let baseline = server();
    let state = tempdir().unwrap();
    writer(&baseline)
        .import(src.path(), state.path(), &opts(), |_| {})
        .unwrap();
    let calls = import_calls(&baseline);
    assert_eq!(calls, 8); // read_log, five nonempty-file PUTs, two appends, no probes
    let expected = snapshot(&baseline);
    for k in 1..=calls {
        let r = server();
        let w = writer(&r);
        let state = tempdir().unwrap();
        r.fail_after(k - 1, 1, RemoteError::Network("cut".into()));
        assert!(
            matches!(
                w.import(src.path(), state.path(), &opts(), |_| {}),
                Err(Error::Remote(RemoteError::Network(_)))
            ),
            "call {k}/{calls}"
        );
        let result = writer(&r)
            .import(src.path(), state.path(), &opts(), |_| {})
            .unwrap();
        assert!(result.is_success(), "{result:?}");
        assert_eq!(snapshot(&r), expected, "call {k}");
        // With an immutable stable source, not even a failed run should leave a redundant blob.
        assert_eq!(r.blob_ids().len(), baseline.blob_ids().len());
    }
}

type PutFault = Box<dyn Fn(usize, &Hash, &[u8]) -> Option<RemoteError> + Send + Sync>;

/// Deliberately lose *successful* responses as well. This covers the ambiguity between an
/// acknowledged server-side append and a process that hasn't committed its local receipt.
struct Flaky {
    r: MemoryRemote,
    // First page from the original server, subsequent pages from a restored backup.
    first_page: Option<MemoryRemote>,
    first_frame_id: Option<Id>,
    every: usize,
    limit: usize,
    calls: AtomicUsize,
    lost_appends: AtomicUsize,
    overlap: Option<(usize, std::sync::Barrier)>,
    arrivals: AtomicUsize,
    panic_on_first_put: bool,
    unusable_create_reply: bool,
    active: AtomicUsize,
    peak: AtomicUsize,
    put_fault: Option<PutFault>,
    /// Writer-issued HEADs; excludes this wrapper's own append-before-blob checks.
    heads: AtomicUsize,
    missing_requests: Mutex<Vec<Vec<Hash>>>,
}
impl Flaky {
    fn new(every: usize, limit: usize) -> Self {
        Self {
            r: server(),
            first_page: None,
            first_frame_id: None,
            every,
            limit,
            calls: 0.into(),
            lost_appends: 0.into(),
            overlap: None,
            arrivals: 0.into(),
            panic_on_first_put: false,
            unusable_create_reply: false,
            active: 0.into(),
            peak: 0.into(),
            put_fault: None,
            heads: 0.into(),
            missing_requests: Default::default(),
        }
    }
    fn after<T>(&self, result: RemoteResult<T>, append: bool) -> RemoteResult<T> {
        let pos = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if pos <= self.limit && pos.is_multiple_of(self.every) {
            if append && result.is_ok() {
                self.lost_appends.fetch_add(1, Ordering::SeqCst);
            }
            Err(RemoteError::Network("lost response".into()))
        } else {
            result
        }
    }
}
impl ssync_writer::SingleAttemptRemote for Flaky {}
impl Remote for Flaky {
    fn put_blob(&self, id: &Hash, b: &[u8]) -> RemoteResult<PutOutcome> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let pos = self.arrivals.fetch_add(1, Ordering::SeqCst);
        if let Some((n, barrier)) = &self.overlap
            && pos < *n
        {
            barrier.wait();
        }
        assert!(
            !self.panic_on_first_put || pos != 0,
            "injected worker panic"
        );
        let result = match self.put_fault.as_ref().and_then(|f| f(pos, id, b)) {
            Some(e) => Err(e),
            None => self.after(self.r.put_blob(id, b), false),
        };
        self.active.fetch_sub(1, Ordering::SeqCst);
        result
    }
    fn missing_blobs(&self, ids: &[Hash]) -> RemoteResult<Vec<Hash>> {
        self.missing_requests.lock().unwrap().push(ids.to_vec());
        self.after(self.r.missing_blobs(ids), false)
    }
    fn read_log(&self, n: u64, l: u32, m: u64) -> RemoteResult<LogPage> {
        let r = if n == 0 {
            self.first_page.as_ref().unwrap_or(&self.r)
        } else {
            &self.r
        };
        let mut page = self.after(r.read_log(n, l, m), false)?;
        if let Some(id) = self.first_frame_id
            && let Some(frame) = page.entries.first_mut().filter(|frame| frame.seq == 1)
        {
            frame.record_id = id;
        }
        Ok(page)
    }
    fn append_log(&self, id: &Id, b: &[u8], head: Option<u64>) -> RemoteResult<u64> {
        let fx = fixture();
        let key = fx
            .header
            .open_with_recovery_key(&fx.recovery)
            .unwrap()
            .log_key();
        let r = open_record(&key, fx.header.vault_id(), id, b).unwrap();
        for op in r.ops {
            let Some(op::Kind::Put(p)) = op.kind else {
                panic!("not a put")
            };
            if let Some(f) = p.file {
                for i in 0..f.chunk_id_count() {
                    assert!(self.r.has_blob(&f.chunk_id(i as u64).unwrap()).unwrap());
                }
                if let Some(t) = &f.thumb {
                    assert!(
                        self.r
                            .has_blob(&t.blob_id.as_slice().try_into().unwrap())
                            .unwrap()
                    );
                }
            }
        }
        self.after(self.r.append_log(id, b, head), true)
    }
    fn stats(&self) -> RemoteResult<ServerStats> {
        self.r.stats()
    }
    fn get_blob(&self, id: &Hash) -> RemoteResult<Vec<u8>> {
        self.r.get_blob(id)
    }
    fn has_blob(&self, id: &Hash) -> RemoteResult<bool> {
        self.heads.fetch_add(1, Ordering::SeqCst);
        self.after(self.r.has_blob(id), false)
    }
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        self.r.get_vault()
    }
    fn create_vault(&self, b: &[u8]) -> RemoteResult<()> {
        self.r.create_vault(b)?;
        if self.unusable_create_reply {
            return Err(RemoteError::Protocol("body on 201".into()));
        }
        Ok(())
    }
    fn replace_vault(&self, b: &[u8], tag: &str) -> RemoteResult<()> {
        self.after(self.r.replace_vault(b, tag), false)
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.r.log_head()
    }
    fn wait_log(&self, n: u64, t: u32) -> RemoteResult<u64> {
        self.r.wait_log(n, t)
    }
}

#[test]
fn a_rejected_frame_cannot_hide_a_later_authentic_pending_receipt() {
    let mut remote = Flaky::new(3, 3);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("photo", b"original")]);
    assert_eq!(remote.r.append_log(&[1; 16], &[1], None).unwrap(), 1);
    assert!(matches!(
        writer(&remote).import(src.path(), state.path(), &opts(), |_| {}),
        Err(Error::Remote(RemoteError::Network(_)))
    ));
    assert_eq!(remote.lost_appends.load(Ordering::SeqCst), 1);
    let (id, sealed): (Id, Vec<u8>) = writer_db(state.path())
        .query_row("SELECT id,sealed FROM pending", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    let page = remote.r.read_log(1, 10, 1 << 20).unwrap();
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].seq, 2);
    assert_eq!(page.entries[0].record_id, id);
    assert_eq!(page.entries[0].payload, sealed);

    // The earlier malformed frame claims the pending ID; the landed frame is intact.
    remote.first_frame_id = Some(id);
    let before = remote.r.call_count(CallKind::AppendLog);
    let report = writer(&remote)
        .import(src.path(), state.path(), &opts(), |_| {})
        .unwrap();
    assert_eq!(remote.r.call_count(CallKind::AppendLog), before);
    assert!(
        report.is_success(),
        "the genuine frame is present: {report:?}"
    );
    assert!(report.warnings.iter().any(|w| w.starts_with("seq 1:")));
    assert_eq!((report.imported_files, report.unchanged_files), (0, 1));
    assert_eq!(remote.r.log_head().unwrap(), 2);
}

#[test]
fn falling_head_between_pages_must_not_certify_a_lost_photo() {
    let old = server();
    let mut switched = Flaky::new(1, 0);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let fx = fixture();
    let key = fx
        .header
        .open_with_recovery_key(&fx.recovery)
        .unwrap()
        .log_key();
    let make = |counter| {
        let id = ssync_format::random_id().unwrap();
        let op = ssync_format::Op::put(ssync_format::PutNode {
            id: ssync_format::random_id().unwrap().to_vec(),
            parent_id: vec![0; 16],
            name: format!("folder-{counter}"),
            kind: ssync_format::NodeKind::Dir as i32,
            ..Default::default()
        });
        let record = ssync_format::LogRecord {
            device_id: vec![3; 16],
            device_counter: counter,
            ops: vec![op],
            ..Default::default()
        };
        (
            id,
            ssync_format::seal_record(&key, fx.header.vault_id(), &id, &record).unwrap(),
        )
    };
    // Backup and original have exactly the same first 255 immutable records.
    for i in 1..=255 {
        let (id, b) = make(i);
        for r in [&old, &switched.r] {
            r.append_log(&id, &b, None).unwrap();
        }
    }
    put_files(src.path(), &[("photo", b"only photo bytes")]);
    writer(&old)
        .import(src.path(), state.path(), &opts(), |_| {})
        .unwrap();
    let (id, b) = make(256);
    assert_eq!(old.append_log(&id, &b, None).unwrap(), 257);
    assert_eq!(switched.r.append_log(&id, &b, None).unwrap(), 256);
    switched.first_page = Some(old);
    let result = writer(&switched).import(src.path(), state.path(), &opts(), |_| {});
    assert!(switched.r.blob_ids().is_empty());
    assert!(
        !result
            .as_ref()
            .is_ok_and(|r| r.is_success() && r.unchanged_files == 1),
        "first page promised 257, second ends at 256 on the backup: {result:?}; real blobs=0"
    );
}

#[test]
fn create_reconciles_a_non_network_unusable_reply_by_exact_bytes() {
    let mut remote = Flaky::new(1, 0);
    remote.r = MemoryRemote::new();
    remote.unusable_create_reply = true;
    let (_, key) = ssync_writer::Writer::create(&remote, "pw").unwrap();
    ssync_format::VaultHeader::from_json(&remote.get_vault().unwrap().unwrap().bytes)
        .unwrap()
        .open_with_recovery_key(&key)
        .unwrap();
}

fn busy(delay: Duration) -> RemoteError {
    RemoteError::RateLimited {
        code: "upload_busy".into(),
        retry_after: Some(delay),
    }
}

#[test]
fn import_busy_retries_only_the_exact_refused_blob_and_keeps_progress() {
    let mut remote = Flaky::new(1, 0);
    let first = Mutex::new(None);
    let delay = Duration::from_millis(30);
    remote.put_fault = Some(Box::new(move |pos, id, bytes| {
        let mut first = first.lock().unwrap();
        match pos {
            1 => {
                *first = Some((*id, bytes.to_vec(), Instant::now()));
                Some(busy(delay))
            }
            2 => {
                let (old_id, old_bytes, at) = first.take().unwrap();
                assert_eq!((*id, bytes), (old_id, old_bytes.as_slice()));
                assert!(at.elapsed() >= delay);
                None
            }
            _ => None,
        }
    }));
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("a", b"keep"), ("b", b"recover")]);
    let options = ssync_writer::ImportOptions { jobs: 1, ..opts() };
    let progress = Mutex::new(ssync_writer::Progress::default());
    let result = writer(&remote)
        .import(src.path(), state.path(), &options, |p| {
            let mut last = progress.lock().unwrap();
            assert!(p.bytes_read >= last.bytes_read && p.bytes_done >= last.bytes_done);
            if p.files_acked > 0 {
                assert_eq!(remote.r.call_count(CallKind::AppendLog), 1);
            }
            last.clone_from(p);
        })
        .unwrap();
    assert_eq!(result.imported_files, 2);
    let last = progress.into_inner().unwrap();
    assert_eq!(
        (
            last.bytes_read,
            last.bytes_acked,
            last.files_done,
            last.files_acked
        ),
        (11, 11, 2, 2)
    );
    assert_eq!(remote.arrivals.load(Ordering::SeqCst), 3);
    assert_eq!(remote.r.call_count(CallKind::PutBlob), 2);
    assert_eq!(decrypt(&remote.r, &file_info(&remote.r, "a")[0]), b"keep");
    assert_eq!(
        decrypt(&remote.r, &file_info(&remote.r, "b")[0]),
        b"recover"
    );
}

#[test]
fn import_busy_exhaustion_and_cancellation_leave_staged_blobs_resumable() {
    let options = ssync_writer::ImportOptions { jobs: 1, ..opts() };
    let delay = Duration::from_millis(10);
    for (cancel, refusal, calls) in [
        (false, busy(delay), 4),
        (false, busy(Duration::from_secs(60)), 2),
        (true, busy(Duration::from_secs(5)), 2),
        (
            false,
            RemoteError::RateLimited {
                code: "rate_limited".into(),
                retry_after: Some(delay),
            },
            2,
        ),
        (
            false,
            RemoteError::RateLimited {
                code: "upload_busy".into(),
                retry_after: None,
            },
            2,
        ),
    ] {
        let mut remote = Flaky::new(1, 0);
        let (tx, rx) = mpsc::channel();
        let (cancel_tx, cancel_rx) = mpsc::channel();
        let error = refusal.clone();
        remote.put_fault = Some(Box::new(move |pos, _, _| {
            if pos == 1 {
                tx.send(()).unwrap();
            }
            (pos != 0).then(|| error.clone())
        }));
        let src = tempdir().unwrap();
        let state = tempdir().unwrap();
        put_files(src.path(), &[("a", b"keep"), ("b", b"resume")]);
        let stop = Arc::new(TransportInterrupt::new());
        struct Interruptible<'a>(&'a Flaky, &'a TransportInterrupt);
        impl ssync_writer::WriterTransport for Interruptible<'_> {
            fn requests(&self) -> &dyn Remote {
                self.0
            }
            fn commits(&self) -> &dyn ssync_writer::SingleAttemptRemote {
                self.0
            }
            fn import_interrupt(&self) -> Option<&TransportInterrupt> {
                Some(self.1)
            }
        }
        let transport = Interruptible(&remote, &stop);
        let progress = Mutex::new(ssync_writer::Progress::default());
        let result = std::thread::scope(|s| {
            if cancel {
                let stop = &stop;
                s.spawn(move || {
                    rx.recv_timeout(Duration::from_secs(20)).unwrap();
                    std::thread::sleep(Duration::from_millis(100));
                    cancel_tx.send(Instant::now()).unwrap();
                    stop.interrupt();
                });
            }
            writer(&transport).import(src.path(), state.path(), &options, |p| {
                progress.lock().unwrap().clone_from(p);
            })
        });
        let expected = if cancel {
            assert!(cancel_rx.try_recv().unwrap().elapsed() < Duration::from_secs(3));
            RemoteError::BadRequest("import interrupted".into())
        } else {
            refusal
        };
        assert!(matches!(result, Err(Error::Remote(e)) if e == expected));
        assert_eq!(remote.arrivals.load(Ordering::SeqCst), calls);
        assert_eq!(remote.r.call_count(CallKind::AppendLog), 0);
        assert_eq!(remote.r.call_count(CallKind::PutBlob), 1);
        let last = progress.into_inner().unwrap();
        assert_eq!(
            (last.files_done, last.files_acked, last.bytes_read),
            (1, 0, 10)
        );

        let resumed = writer(&remote.r)
            .import(src.path(), state.path(), &options, |_| {})
            .unwrap();
        assert_eq!(resumed.imported_files, 2);
        assert_eq!(remote.r.call_count(CallKind::PutBlob), 2);
        assert_eq!(remote.r.call_count(CallKind::AppendLog), 1);
        assert_eq!(decrypt(&remote.r, &file_info(&remote.r, "a")[0]), b"keep");
        assert_eq!(decrypt(&remote.r, &file_info(&remote.r, "b")[0]), b"resume");
    }
}

#[test]
#[ignore = "requires SSYNC_SERVER_BIN built from the limits-enabled server pin"]
fn default_import_jobs_against_two_upload_slots() {
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
    };

    struct Server(Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let data = tempfile::Builder::new()
        .prefix("sw-")
        .tempdir_in("/tmp")
        .unwrap();
    let token = "local-writer-test-disposable-token-0123456789";
    let mut server = Server(
        Command::new(std::env::var_os("SSYNC_SERVER_BIN").expect("set SSYNC_SERVER_BIN"))
            .arg("--data-dir")
            .arg(data.path())
            .args(["--listen", "127.0.0.1:0", "--enable-limits"])
            .env("SSYNC_TOKENS", token)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line
        .trim()
        .strip_prefix("listening on ")
        .expect("server ready");
    let raw = HttpRemote::new(&format!("http://{addr}"), token).unwrap();
    raw.create_vault(&fixture().header.to_json().unwrap())
        .unwrap();
    let retry = ssync_writer::ImportRetries::new(raw.clone());
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    for i in 0..8u8 {
        let mut data = vec![0; WRITER_CHUNK_SIZE as usize];
        blake3::Hasher::new()
            .update(&[i])
            .finalize_xof()
            .fill(&mut data);
        fs::write(src.path().join(format!("f{i}.bin")), data).unwrap();
    }
    assert_eq!(opts().jobs, 16);
    let result = writer(&retry).import(src.path(), state.path(), &opts(), |_| {});
    let stats = raw.stats().unwrap();
    assert!(
        result.is_ok(),
        "{result:?}; landed={}, head={}",
        stats.blob_count,
        stats.log_head
    );
    let report = result.unwrap();
    assert!(report.is_success(), "{report:?}");
    assert_eq!(
        (report.imported_files, stats.blob_count, stats.log_head),
        (8, 8, 1)
    );
    for (_, record) in records(&raw) {
        for entry in record.ops {
            let Some(op::Kind::Put(put)) = entry.kind else {
                panic!("not a put")
            };
            assert!(
                decrypt(&raw, &put.file.unwrap()) == fs::read(src.path().join(put.name)).unwrap()
            );
        }
    }
}

#[test]
fn import_retries_reads_but_never_the_committing_post() {
    let raw = server();
    let retry = ssync_writer::ImportRetries::new(raw.clone());
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("photo", b"original")]);
    let session = writer(&retry);
    raw.fail_after(0, 1, RemoteError::Network("replay read".into()));
    let once = std::sync::Once::new();
    let result = session.import(src.path(), state.path(), &opts(), |p| {
        if p.files_done == 1 {
            once.call_once(|| raw.fail_after(0, 1, RemoteError::Network("committing post".into())));
        }
    });
    assert!(matches!(
        result,
        Err(Error::Remote(RemoteError::Network(_)))
    ));
    assert_eq!(raw.call_count(CallKind::ReadLog), 2);
    assert_eq!(raw.call_count(CallKind::AppendLog), 1);
    assert_eq!(raw.log_head().unwrap(), 0);
}

#[test]
fn password_change_reconciles_lost_reply_by_exact_header() {
    for retry in [false, true] {
        let remote = Flaky::new(1, 1);
        let store = remote.r.clone();
        let r = RetryRemote::with_policy(
            remote,
            u32::from(retry),
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
        );
        ssync_writer::change_password(&r, "shared test password", "replacement").unwrap();
        let head = ssync_format::VaultHeader::from_json(&store.get_vault().unwrap().unwrap().bytes)
            .unwrap();
        let master = head.open_with_password("replacement").unwrap();
        head.verify_with_master_key(&master, fixture().header.vault_id())
            .unwrap();
        head.open_with_recovery_key(&fixture().recovery).unwrap();
        // A conditional vault write is never repeated by the retry layer: the lost reply is settled by
        // reading the header back, whatever the retry policy.
        assert_eq!(store.call_count(CallKind::ReplaceVault), 1);
    }
    let remote = server();
    let before = remote.get_vault().unwrap().unwrap();
    remote.fail_after(1, 1, RemoteError::Network("request lost".into()));
    assert!(ssync_writer::change_password(&remote, "shared test password", "replacement").is_err());
    assert_eq!(remote.get_vault().unwrap().unwrap(), before);
}

#[test]
fn lose_every_kth_successful_reply_and_rerun_until_complete() {
    let src = tempdir().unwrap();
    put_files(
        src.path(),
        &[
            ("d/a", b"one"),
            ("d/b", b"two"),
            ("root", b"three"),
            ("d/zero", b""),
        ],
    );
    let base = server();
    let state = tempdir().unwrap();
    writer(&base)
        .import(src.path(), state.path(), &opts(), |_| {})
        .unwrap();
    let calls = import_calls(&base);
    let expected = snapshot(&base);
    let mut lost = 0;
    for k in 1..=calls {
        // A bounded fault period lets even k=1 (total outage) eventually recover.
        let remote = Flaky::new(k, 30);
        let state = tempdir().unwrap();
        let mut tries = 0;
        loop {
            tries += 1;
            assert!(tries <= 31);
            match writer(&remote).import(src.path(), state.path(), &opts(), |_| {}) {
                Ok(report) => {
                    assert!(report.is_success());
                    break;
                }
                Err(Error::Remote(RemoteError::Network(_))) => continue,
                Err(e) => panic!("k={k}: {e}"),
            }
        }
        assert!(tries > 1);
        assert_eq!(snapshot(&remote.r), expected, "every {k}");
        assert_eq!(
            remote.r.call_count(CallKind::PutBlob),
            3,
            "resent already stored blob"
        );
        lost += remote.lost_appends.load(Ordering::SeqCst);
    }
    assert!(lost > 0, "must exercise accepted append with lost response");
}

#[test]
fn two_jobs_overlap_puts_but_never_exceed_the_window() {
    let mut remote = Flaky::new(1, 0);
    remote.overlap = Some((2, std::sync::Barrier::new(2)));
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let data = vec![93; WRITER_CHUNK_SIZE as usize * 2 + 123];
    put_files(src.path(), &[("three-chunks", &data)]);
    let mut options = opts();
    options.jobs = 2;
    writer(&remote)
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    assert_eq!(remote.r.call_count(CallKind::PutBlob), 3);
    assert_eq!(remote.peak.load(Ordering::SeqCst), 2);
    assert_eq!(
        decrypt(&remote.r, &file_info(&remote.r, "three-chunks")[0]),
        data
    );
}

#[test]
fn many_files_overlap_without_multiplying_full_chunk_windows() {
    let mut remote = Flaky::new(1, 0);
    remote.overlap = Some((4, std::sync::Barrier::new(4)));
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    for i in 0..8 {
        fs::write(
            src.path().join(format!("large-{i}")),
            vec![i; WRITER_CHUNK_SIZE as usize],
        )
        .unwrap();
    }
    let mut options = opts();
    options.jobs = 32;
    let report = writer(&remote)
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    assert_eq!(report.imported_files, 8);
    // One 4 MiB chunk per file. With a 16 MiB shared input budget no more than four
    // of these PUTs may be live, even though the user permits 32 workers.
    let peak = remote.peak.load(Ordering::SeqCst);
    assert!(
        (2..=4).contains(&peak),
        "peak full chunks in flight = {peak}"
    );
    for i in 0..8 {
        let info = file_info(&remote.r, &format!("large-{i}"));
        assert_eq!(info.len(), 1);
        assert_eq!(
            decrypt(&remote.r, &info[0]),
            vec![i; WRITER_CHUNK_SIZE as usize]
        );
    }
}

#[test]
fn worker_failure_releases_chunk_permits_and_journal_waiters() {
    for panic in [false, true] {
        let mut remote = Flaky::new(1, if panic { 0 } else { 1 });
        remote.panic_on_first_put = panic;
        remote.overlap = Some((4, std::sync::Barrier::new(4)));
        let src = tempdir().unwrap();
        let state = tempdir().unwrap();
        for i in 0..8 {
            fs::File::create(src.path().join(i.to_string()))
                .unwrap()
                .set_len(u64::from(WRITER_CHUNK_SIZE))
                .unwrap();
        }
        // read_log is the first counted call; put the transport fault at the next boundary.
        remote.every = 2;
        remote.limit *= 2;
        let run = || writer(&remote).import(src.path(), state.path(), &opts(), |_| {});
        let error = run().unwrap_err();
        assert!(matches!(
            (panic, error),
            (true, Error::State(_)) | (false, Error::Remote(RemoteError::Network(_)))
        ));
        assert_eq!(remote.r.log_head().unwrap(), 0);
        assert!(run().unwrap().is_success());
        assert_eq!(snapshot(&remote.r).len(), 8);
    }
}

#[test]
fn resume_partial_large_file_checks_missing_and_never_resends_present_prefix() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let data = vec![11; WRITER_CHUNK_SIZE as usize + 21];
    put_files(src.path(), &[("large", &data)]);
    let mut options = opts();
    options.jobs = 1;
    // read_log and PUT #0 succeeded. Fail before PUT #1.
    r.fail_after(2, 1, RemoteError::Network("offline".into()));
    assert!(
        w.import(src.path(), state.path(), &options, |_| {})
            .is_err()
    );
    assert_eq!(r.log_head().unwrap(), 0);
    let first = r.blob_ids();
    assert_eq!(first.len(), 1);
    let db = writer_db(state.path());
    let committed: i64 = db
        .query_row("SELECT count(*) FROM imported", [], |row| row.get(0))
        .unwrap();
    assert_eq!(committed, 0);
    let staged: [u8; 32] = db
        .query_row("SELECT fk FROM staging", [], |row| row.get(0))
        .unwrap();
    drop(db);
    let before = r.call_count(CallKind::HasBlob);
    let rerun = writer(&r)
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    assert_eq!(rerun.imported_files, 1);
    let files = file_info(&r, "large");
    assert_eq!(files[0].file_key, staged);
    assert_eq!(files[0].chunk_id(0), Some(first[0]));
    assert_eq!(decrypt(&r, &files[0]), data);
    assert_eq!(r.call_count(CallKind::PutBlob), 3); // includes the rejected PUT for #1
    assert_eq!(r.blob_ids().len(), 2);
    assert_eq!(r.call_count(CallKind::HasBlob) - before, 2);
    assert_eq!(r.call_count(CallKind::MissingBlobs), 0);
}

/// Deterministic, incompressible bytes for chunk `index` of the Q1 threshold fixture.
fn threshold_chunk(index: usize, len: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64 ^ (index as u64 + 1).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// Q1 large-file resume past the 64-id HEAD threshold: one file at the 8 MiB tier with 66
/// chunks, interrupted before the last PUT. A reopened writer probes all journaled chunks with
/// one missing-list request (no HEAD), re-sends only the unacknowledged chunk, appends once,
/// and a fresh reader decrypts the exact source bytes.
#[test]
fn resume_large_file_past_head_threshold_probes_once_and_resends_only_unacknowledged() {
    use ssync_format::blob::WRITER_CHUNK_SIZE_8M;
    use std::collections::BTreeSet;
    use std::io::Write;
    const CHUNKS: usize = 66;
    const TAIL: usize = 4099;
    let chunk = WRITER_CHUNK_SIZE_8M as usize;
    let len = |i: usize| if i + 1 == CHUNKS { TAIL } else { chunk };
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    {
        let mut file = std::io::BufWriter::new(fs::File::create(src.path().join("large")).unwrap());
        for i in 0..CHUNKS {
            file.write_all(&threshold_chunk(i, len(i))).unwrap();
        }
        file.into_inner().unwrap().sync_all().unwrap();
    }
    let size = (CHUNKS - 1) * chunk + TAIL;
    assert_eq!(
        fs::metadata(src.path().join("large")).unwrap().len(),
        size as u64
    );
    let mut options = opts();
    options.jobs = 1;

    let mut first = Flaky::new(1, 0);
    first.put_fault = Some(Box::new(|pos, _, _| {
        (pos + 1 >= CHUNKS).then(|| RemoteError::Network("cut before last chunk".into()))
    }));
    let r = first.r.clone();
    assert!(matches!(
        writer(&first).import(src.path(), state.path(), &options, |_| {}),
        Err(Error::Remote(RemoteError::Network(_)))
    ));
    drop(first);
    assert_eq!(r.log_head().unwrap(), 0);
    assert_eq!(r.call_count(CallKind::AppendLog), 0);
    assert_eq!(r.call_count(CallKind::PutBlob), CHUNKS - 1);
    let acknowledged: BTreeSet<Hash> = r.blob_ids().into_iter().collect();
    assert_eq!(acknowledged.len(), CHUNKS - 1);
    assert!(acknowledged.len() > 64);
    let journaled: Vec<(i64, Hash)> = {
        let db = writer_db(state.path());
        let committed: i64 = db
            .query_row("SELECT count(*) FROM imported", [], |row| row.get(0))
            .unwrap();
        assert_eq!(committed, 0);
        let mut q = db
            .prepare("SELECT idx, blob FROM chunks WHERE idx >= 0 ORDER BY idx")
            .unwrap();
        q.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        journaled.iter().map(|&(i, _)| i).collect::<Vec<_>>(),
        (0..CHUNKS as i64).collect::<Vec<_>>()
    );
    let unacknowledged: Vec<Hash> = journaled
        .iter()
        .map(|&(_, id)| id)
        .filter(|id| !acknowledged.contains(id))
        .collect();
    assert_eq!(unacknowledged, vec![journaled[CHUNKS - 1].1]);

    // Reopen from persisted state with a new writer and transport.
    let base = |k| r.call_count(k);
    let (heads, missing, puts, appends) = (
        base(CallKind::HasBlob),
        base(CallKind::MissingBlobs),
        base(CallKind::PutBlob),
        base(CallKind::AppendLog),
    );
    let resent = Arc::new(Mutex::new(Vec::new()));
    let mut second = Flaky::new(1, 0);
    second.r = r.clone();
    let log = resent.clone();
    second.put_fault = Some(Box::new(move |_, id, _| {
        log.lock().unwrap().push(*id);
        None
    }));
    let report = writer(&second)
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    assert_eq!(second.heads.load(Ordering::SeqCst), 0);
    let requests = std::mem::take(&mut *second.missing_requests.lock().unwrap());
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].len(), CHUNKS);
    assert_eq!(
        requests[0].iter().copied().collect::<BTreeSet<_>>(),
        journaled.iter().map(|&(_, id)| id).collect()
    );
    drop(second);
    assert!(report.is_success(), "{report:?}");
    assert_eq!(report.imported_files, 1);
    assert_eq!(r.call_count(CallKind::MissingBlobs) - missing, 1);
    // Flaky::append_log checks every referenced chunk with HEAD before forwarding the append.
    assert_eq!(r.call_count(CallKind::HasBlob) - heads, CHUNKS);
    assert_eq!(r.call_count(CallKind::PutBlob) - puts, 1);
    assert_eq!(r.call_count(CallKind::AppendLog) - appends, 1);
    // The unacknowledged last chunk is sealed again (fresh blob id); no acknowledged id is sent.
    let resent = resent.lock().unwrap().clone();
    assert_eq!(resent.len(), 1);
    assert!(resent.iter().all(|id| !acknowledged.contains(id)));
    assert_eq!(r.log_head().unwrap(), 1);

    let files = file_info(&r, "large");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].chunk_size, WRITER_CHUNK_SIZE_8M);
    assert_eq!(files[0].chunk_id_count(), CHUNKS);
    for &(i, id) in &journaled[..CHUNKS - 1] {
        assert_eq!(files[0].chunk_id(i as u64), Some(id), "chunk {i}");
    }
    assert_eq!(files[0].chunk_id(CHUNKS as u64 - 1), Some(resent[0]));
    assert!(!r.blob_ids().contains(&unacknowledged[0]));
    assert_eq!(r.blob_ids().len(), CHUNKS);
    let plain = decrypt(&r, &files[0]);
    assert_eq!(plain.len(), size);
    for i in 0..CHUNKS {
        assert!(
            plain[i * chunk..i * chunk + len(i)] == threshold_chunk(i, len(i)),
            "chunk {i} bytes differ"
        );
    }
    drop(plain);

    // A further run is unchanged: no probe, PUT or committing append is repeated.
    let (heads, missing, puts, appends) = (
        base(CallKind::HasBlob),
        base(CallKind::MissingBlobs),
        base(CallKind::PutBlob),
        base(CallKind::AppendLog),
    );
    let again = writer(&r)
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    assert_eq!((again.imported_files, again.unchanged_files), (0, 1));
    assert_eq!(
        [
            r.call_count(CallKind::HasBlob) - heads,
            r.call_count(CallKind::MissingBlobs) - missing,
            r.call_count(CallKind::PutBlob) - puts,
            r.call_count(CallKind::AppendLog) - appends,
        ],
        [0; 4]
    );
    assert_eq!(r.log_head().unwrap(), 1);
    assert_eq!(file_info(&r, "large").len(), 1);
}

#[test]
fn changed_staged_chunk_with_restored_mtime_discards_key() {
    use std::io::Write;
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = src.path().join("photo");
    let mut file = fs::File::create(&path).unwrap();
    file.set_len(u64::from(WRITER_CHUNK_SIZE) + 1).unwrap();
    let mtime = file.metadata().unwrap().modified().unwrap();
    let mut options = opts();
    options.jobs = 1;
    r.fail_after(2, 1, RemoteError::Network("stop".into()));
    assert!(
        w.import(src.path(), state.path(), &options, |_| {})
            .is_err()
    );
    let old: [u8; 32] = writer_db(state.path())
        .query_row("SELECT fk FROM staging", [], |r| r.get(0))
        .unwrap();
    file.write_all(b"different prefix").unwrap();
    file.set_modified(mtime).unwrap();
    assert!(
        w.import(src.path(), state.path(), &options, |_| {})
            .unwrap()
            .is_success()
    );
    let f = file_info(&r, "photo");
    assert_eq!(f.len(), 1);
    assert_ne!(f[0].file_key, old);
    assert_eq!(decrypt(&r, &f[0]), fs::read(path).unwrap());
}

#[test]
fn resume_after_edit_to_unjournaled_suffix_discards_staged_key() {
    use std::{
        fs::File,
        os::unix::fs::FileExt,
        time::{Duration, UNIX_EPOCH},
    };

    // Fresh encryption no longer sends a missing query. Lose the first PUT reply
    // after storage (read_log, PUT), before the worker starts the suffix window.
    let remote = Flaky::new(2, 2);
    let r = remote.r.clone();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let w = writer(&remote);
    let path = src.path().join("movie");
    let chunk = WRITER_CHUNK_SIZE as usize;
    fs::write(&path, vec![1; chunk + 1]).unwrap();
    let stamp = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    File::open(&path).unwrap().set_modified(stamp).unwrap();
    let mut options = opts();
    options.jobs = 1;
    // The prefix is journaled and PUT; the next window is not journaled.
    assert!(
        w.import(src.path(), state.path(), &options, |_| {})
            .is_err()
    );
    assert_eq!(r.log_head().unwrap(), 0);
    let db = writer_db(state.path());
    let old_key: [u8; 32] = db
        .query_row("SELECT fk FROM staging", [], |row| row.get(0))
        .unwrap();
    let saved: i64 = db
        .query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(saved, 1);
    assert_eq!(r.blob_ids().len(), 1);
    drop(db);
    // Import from a source updated by a timestamp-preserving copy: same inode,
    // size, mtime and unchanged cached prefix, *different* file content.
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.write_all_at(&[2], chunk as u64).unwrap();
    file.set_modified(stamp).unwrap();
    drop(file);
    w.import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    let versions = file_info(&r, "movie");
    assert_eq!(versions.len(), 1);
    assert_eq!(decrypt(&r, &versions[0])[chunk], 2);
    assert!(
        versions[0].file_key != old_key,
        "staged FK survived changed file content"
    );
}

#[test]
fn changed_in_progress_file_drops_old_key_and_candidates() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let w = writer(&r);
    put_files(
        src.path(),
        &[("x", &vec![99; WRITER_CHUNK_SIZE as usize + 1])],
    );
    let mut options = opts();
    options.jobs = 1;
    r.fail_after(2, 1, RemoteError::Network("offline".into()));
    assert!(
        w.import(src.path(), state.path(), &options, |_| {})
            .is_err()
    );
    let db = writer_db(state.path());
    let old_key: [u8; 32] = db
        .query_row("SELECT fk FROM staging", [], |r| r.get(0))
        .unwrap();
    fs::write(src.path().join("x"), b"replacement").unwrap();
    w.import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    let new = file_info(&r, "x");
    assert_eq!(new.len(), 1);
    assert_ne!(new[0].file_key, old_key);
    assert_eq!(decrypt(&r, &new[0]), b"replacement");
    assert_eq!(r.blob_ids().len(), 2); // no delete protocol, the abandoned old blob remains.
}
