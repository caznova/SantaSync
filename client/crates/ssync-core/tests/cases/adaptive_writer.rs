use super::parity::{Progress, req};
use super::*;
use ssync_core::{ByteSource, CancelToken, ConflictPolicy, WriterOptions};

// Generated, incompressible source: bounded memory even for the 800 MiB wire gate.
pub(super) struct Generated {
    pub(super) size: u64,
    pub(super) edit_chunks: u64,
    pub(super) chunk: u64,
}
impl ByteSource for Generated {
    fn len(&self) -> ssync_core::Result<u64> {
        Ok(self.size)
    }
    fn read(&self, offset: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
        let mut out = vec![0; len as usize];
        // Chunk-local XOF stream; deterministic and high entropy, no compression credit.
        let index = offset / self.chunk;
        let mut h = blake3::Hasher::new();
        h.update(&index.to_le_bytes());
        h.update(&[u8::from(index < self.edit_chunks)]);
        let mut xof = h.finalize_xof();
        xof.set_position(offset % self.chunk);
        xof.fill(&mut out);
        Ok(out)
    }
}
pub(super) fn send(v: &Vault, name: &str, source: &dyn ByteSource) -> String {
    v.upload_stream(
        req(
            name,
            source.len().unwrap() as usize,
            ConflictPolicy::Overwrite,
        ),
        source,
        &Progress(|_, _| {}),
        &CancelToken::new(),
    )
    .unwrap()
    .node
    .id
}
pub(super) fn info(v: &Vault, id: &str) -> FileInfo {
    v.node_source(id).unwrap().file.unwrap()
}

#[test]
fn ordinary_delta_slots_controls_restart_and_unlinkability() {
    let (f, v) = Fixture::configured();
    let chunk = 4 << 20;
    let mut source = Generated {
        size: chunk * 4,
        edit_chunks: 0,
        chunk,
    };
    let id = send(&v, "data.bin", &source);
    let a = info(&v, &id);
    assert_eq!(a.format_version, 2);
    assert!(a.key_slots.is_empty());
    let digest = fmt::delta::chunk_fingerprint(&source.read(0, chunk as u32).unwrap());
    let db_path = f.tmp.path().join("data/store.db");
    let db = keyed(&db_path, &SECRETS.1);
    let hashes: Vec<u8> = db
        .query_row("SELECT hashes FROM upload_fingerprints", [], |r| r.get(0))
        .unwrap();
    assert_eq!(&hashes[..32], digest.as_slice());
    drop(db);
    for path in [db_path, f.tmp.path().join("data/store.db-wal")] {
        if path.exists() {
            assert!(
                !std::fs::read(path)
                    .unwrap()
                    .windows(32)
                    .any(|bytes| bytes == digest)
            );
        }
    }
    drop(v);
    let v = f.open();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    source.edit_chunks = 1;
    let before = f.remote.call_count(ssync_net::CallKind::PutBlob);
    assert_eq!(send(&v, "data.bin", &source), id);
    let b = info(&v, &id);
    assert_eq!(
        f.remote.call_count(ssync_net::CallKind::PutBlob) - before,
        1
    );
    assert_eq!(b.key_slots.len(), 1);
    assert_eq!(b.chunk_key_slots, [1, 0, 0, 0]);
    assert_ne!(a.chunk_id(0), b.chunk_id(0));
    for i in 1..4 {
        assert_eq!(a.chunk_id(i), b.chunk_id(i));
    }
    for i in 0..4 {
        assert_eq!(
            v.read_file_range(id.clone(), i * chunk, 1024).unwrap(),
            source.read(i * chunk, 1024).unwrap()
        );
    }
    let other = send(&v, "other.bin", &source);
    let c = info(&v, &other);
    assert_ne!(b.file_key, c.file_key);
    for i in 0..4 {
        assert_ne!(b.chunk_id(i), c.chunk_id(i));
    }
    v.set_writer_options(WriterOptions {
        compression: false,
        delta: false,
    })
    .unwrap();
    send(&v, "data.bin", &source);
    let d = info(&v, &id);
    assert!(d.key_slots.is_empty());
    assert_ne!(b.file_key, d.file_key);
    for i in 0..4 {
        assert_ne!(b.chunk_id(i), d.chunk_id(i));
    }
    drop(v);
    let v = f.open();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    assert_eq!(
        v.writer_options().unwrap(),
        WriterOptions {
            compression: false,
            delta: false
        }
    );
    let db = keyed(&f.tmp.path().join("data/store.db"), &SECRETS.1);
    assert_eq!(
        db.query_row("SELECT count(*) FROM upload_fingerprints", [], |r| r
            .get::<_, u64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn operational_slot_limit_and_majority_rekey() {
    let (_f, v) = Fixture::configured();
    let chunk = 4 << 20;
    let mut source = Generated {
        size: chunk * 3,
        edit_chunks: 0,
        chunk,
    };
    let id = send(&v, "slots", &source);
    let initial = info(&v, &id);
    for n in 1..=16 {
        source.edit_chunks = n % 2;
        send(&v, "slots", &source);
        assert_eq!(info(&v, &id).key_slots.len(), n as usize);
    }
    send(&v, "slots", &source);
    let compact = info(&v, &id);
    assert!(compact.key_slots.is_empty());
    assert!(compact.chunk_key_slots.is_empty());
    assert_ne!(initial.file_key, compact.file_key);
    source.edit_chunks = 3;
    send(&v, "slots", &source);
    let majority = info(&v, &id);
    assert!(majority.key_slots.is_empty());
    for i in 0..3 {
        assert_ne!(compact.chunk_id(i), majority.chunk_id(i));
    }
}

#[test]
fn delta_refuses_a_changed_source_or_stale_catalog_base() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ChangesBetweenPasses {
        source: Generated,
        reads: AtomicUsize,
    }
    impl ByteSource for ChangesBetweenPasses {
        fn len(&self) -> ssync_core::Result<u64> {
            self.source.len()
        }
        fn read(&self, offset: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
            let second = self.reads.fetch_add(1, Ordering::Relaxed) >= 3;
            Generated {
                edit_chunks: u64::from(second),
                ..self.source
            }
            .read(offset, len)
        }
    }

    let (f, v) = Fixture::configured();
    let chunk = 4 << 20;
    let source = Generated {
        size: 3 * chunk,
        edit_chunks: 0,
        chunk,
    };
    let id = send(&v, "base.bin", &source);
    let original = info(&v, &id);
    let request = || req("base.bin", source.size as usize, ConflictPolicy::Overwrite);
    let head = f.remote.log_head().unwrap();
    let puts = f.remote.call_count(ssync_net::CallKind::PutBlob);
    let changed = v.upload_stream(
        request(),
        &ChangesBetweenPasses {
            source: Generated { ..source },
            reads: AtomicUsize::new(0),
        },
        &Progress(|_, _| {}),
        &CancelToken::new(),
    );
    assert!(
        matches!(changed, Err(ssync_core::SsyncError::InvalidArgument(s)) if s.contains("content changed"))
    );
    assert_eq!(f.remote.log_head().unwrap(), head);
    assert_eq!(f.remote.call_count(ssync_net::CallKind::PutBlob), puts);

    let racing = v.upload_stream(
        request(),
        &Generated {
            edit_chunks: 1,
            ..source
        },
        &Progress(|done, total| {
            if done == total {
                v.rename_node(id.clone(), "intervening.bin".into()).unwrap();
                v.rename_node(id.clone(), "base.bin".into()).unwrap();
            }
        }),
        &CancelToken::new(),
    );
    assert!(
        matches!(racing, Err(ssync_core::SsyncError::Conflict(s)) if s.contains("base changed"))
    );
    assert_eq!(f.remote.log_head().unwrap(), head + 2);
    assert_eq!(info(&v, &id), original);
}

#[test]
fn queued_delta_resumes_acknowledged_chunk_and_respects_opt_out() {
    let (f, v) = Fixture::configured();
    let chunk = 4 << 20;
    let mut source = Generated {
        size: 4 * chunk,
        edit_chunks: 0,
        chunk,
    };
    let request = || req("queue.bin", (4 * chunk) as usize, ConflictPolicy::Overwrite);
    let progress = Progress(|_, _| {});
    let first = v.transfer_enqueue(request()).unwrap();
    let id = v
        .transfer_run(first, &source, &progress, &CancelToken::new())
        .unwrap()
        .node_id;
    let original = info(&v, &id);
    assert_eq!(original.format_version, 2);
    source.edit_chunks = 1;
    let overwrite = v.transfer_enqueue(request()).unwrap();
    let before = f.remote.call_count(ssync_net::CallKind::PutBlob);
    let stop = CancelToken::new();
    assert!(matches!(
        v.transfer_run(
            overwrite,
            &source,
            &Progress(|done, _| {
                if done > 0 {
                    stop.cancel();
                }
            }),
            &stop
        ),
        Err(ssync_core::SsyncError::Cancelled)
    ));
    assert_eq!(
        f.remote.call_count(ssync_net::CallKind::PutBlob) - before,
        1
    );
    assert_eq!(info(&v, &id), original);
    drop(v);
    let v = f.open();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let finished = v
        .transfer_run(overwrite, &source, &progress, &CancelToken::new())
        .unwrap();
    assert_eq!(finished.state, ssync_core::TransferState::Done);
    assert_eq!(finished.node_id, id);
    assert_eq!(
        f.remote.call_count(ssync_net::CallKind::PutBlob) - before,
        1
    );
    let edited = info(&v, &id);
    assert_eq!(edited.chunk_key_slots, [1, 0, 0, 0]);
    for i in 0..4 {
        assert_eq!(original.chunk_id(i) == edited.chunk_id(i), i != 0);
        assert_eq!(
            v.read_file_range(id.clone(), i * chunk, chunk as u32)
                .unwrap(),
            source.read(i * chunk, chunk as u32).unwrap()
        );
    }
    let opt_out = v.transfer_enqueue(request()).unwrap();
    v.set_writer_options(WriterOptions {
        compression: true,
        delta: false,
    })
    .unwrap();
    v.transfer_run(opt_out, &source, &progress, &CancelToken::new())
        .unwrap();
    let independent = info(&v, &id);
    assert!(independent.key_slots.is_empty());
    for i in 0..4 {
        assert_ne!(edited.chunk_id(i), independent.chunk_id(i));
    }
}

#[test]
fn ordinary_and_durable_upper_tier_refuse_without_framing() {
    struct Short;
    impl ByteSource for Short {
        fn len(&self) -> ssync_core::Result<u64> {
            Ok(0)
        }
        fn read(&self, _: u64, _: u32) -> ssync_core::Result<Vec<u8>> {
            panic!("unexpected read")
        }
    }
    let (f, v) = Fixture::configured();
    let size = fmt::blob::MAX_FILE_SIZE_V2_1T + 1;
    let request = || {
        let mut request = req("large.bin", 0, ConflictPolicy::Overwrite);
        request.size = size;
        request
    };
    let stream = || v.upload_stream(request(), &Short, &Progress(|_, _| {}), &CancelToken::new());
    for result in [stream().map(drop), v.transfer_enqueue(request()).map(drop)] {
        assert!(
            matches!(result, Err(ssync_core::SsyncError::InvalidArgument(s)) if s.contains("file size"))
        );
    }
    f.remote.enable_framed_blobs();
    assert!(
        matches!(stream(), Err(ssync_core::SsyncError::InvalidArgument(s)) if s.contains("source length"))
    );
    // Materialize only the first chunk of the synthetic upper-tier source.
    struct FirstChunk(u64);
    impl ByteSource for FirstChunk {
        fn len(&self) -> ssync_core::Result<u64> {
            Ok(self.0)
        }
        fn read(&self, offset: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
            assert_eq!((offset, len), (0, 16 << 20));
            Ok(vec![5; len as usize])
        }
    }
    v.set_writer_options(WriterOptions {
        compression: false,
        delta: false,
    })
    .unwrap();
    let job = v.transfer_enqueue(request()).unwrap();
    let source = FirstChunk(size);
    for durable in [false, true] {
        let stop = CancelToken::new();
        let progress = Progress(|done, _| {
            if done > 0 {
                stop.cancel()
            }
        });
        let result = if durable {
            v.transfer_run(job, &source, &progress, &stop).map(drop)
        } else {
            v.upload_stream(request(), &source, &progress, &stop)
                .map(drop)
        };
        assert!(matches!(result, Err(ssync_core::SsyncError::Cancelled)));
    }
    let ids = f.remote.blob_ids();
    assert_eq!(ids.len(), 2);
    for id in ids {
        let blob = f.remote.get_blob(&id).unwrap();
        assert_eq!(&blob[..2], &[2, 0]);
        assert_eq!(blob.len(), (16 << 20) + fmt::blob::CHUNK_V2_OVERHEAD);
    }
    assert_eq!(f.remote.log_head().unwrap(), 0);
}

struct Text;
impl ByteSource for Text {
    fn len(&self) -> ssync_core::Result<u64> {
        Ok(64 << 10)
    }
    fn read(&self, _: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
        Ok(vec![b'a'; len as usize])
    }
}
#[test]
fn production_compression_selection_and_off_control() {
    let (f, v) = Fixture::configured();
    for (name, compressed) in [
        ("text.txt", true),
        ("image.jpg", false),
        ("movie.mp4", false),
    ] {
        let id = send(&v, name, &Text);
        let file = info(&v, &id);
        let blob = f.remote.get_blob(&file.chunk_id(0).unwrap()).unwrap();
        assert_eq!(blob[0], 2);
        assert_eq!(blob[1], u8::from(compressed));
        assert_eq!(v.read_file_range(id, 0, 65536).unwrap(), vec![b'a'; 65536]);
    }
    v.set_writer_options(WriterOptions {
        compression: false,
        delta: true,
    })
    .unwrap();
    let id = send(&v, "raw.txt", &Text);
    let file = info(&v, &id);
    assert_eq!(f.remote.get_blob(&file.chunk_id(0).unwrap()).unwrap()[1], 0);
}

#[test]
#[ignore = "800 MiB actual PUT body gate; run explicitly with --ignored --nocapture"]
fn one_percent_edit_measured_upload_bodies_under_two_percent() {
    let (f, v) = Fixture::configured();
    v.set_writer_options(WriterOptions {
        compression: false,
        delta: true,
    })
    .unwrap();
    let chunk = 8 << 20;
    let mut source = Generated {
        size: 100 * chunk,
        edit_chunks: 0,
        chunk,
    };
    let id = send(&v, "wire.bin", &source);
    let a = info(&v, &id);
    assert_eq!(a.chunk_size, chunk as u32);
    let before = f.remote.stats().unwrap();
    let puts = f.remote.call_count(ssync_net::CallKind::PutBlob);
    use ssync_net::CallKind::{AppendLog, BatchPut, PutCheckpoint};
    let calls = || [AppendLog, BatchPut, PutCheckpoint].map(|k| f.remote.call_count(k));
    let [appends, batches, checkpoints] = calls();
    source.edit_chunks = 1;
    assert_eq!(send(&v, "wire.bin", &source), id);
    assert_eq!(calls(), [appends + 1, batches, checkpoints]);
    let b = info(&v, &id);
    let after = f.remote.stats().unwrap();
    let bodies = after.blob_bytes - before.blob_bytes;
    let logs = after.log_bytes - before.log_bytes;
    assert_eq!(f.remote.call_count(ssync_net::CallKind::PutBlob) - puts, 1);
    assert_eq!(bodies, chunk + fmt::blob::CHUNK_V2_OVERHEAD as u64);
    assert!(logs > 0);
    assert_ne!(a.chunk_id(0), b.chunk_id(0));
    assert!((bodies + logs) * 100 < source.size * 2);
    for i in 1..100 {
        assert_eq!(a.chunk_id(i), b.chunk_id(i));
    }
    drop(v);
    let peer = Fixture {
        tmp: tempfile::tempdir().unwrap(),
        remote: f.remote.clone(),
    };
    let reader = peer.open();
    reader
        .configure(URL.into(), TOKEN.into(), "reader".into())
        .unwrap();
    reader
        .unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    reader.sync_now().unwrap();
    assert_eq!(info(&reader, &id).size, source.size);
    for i in 0..100 {
        let restored = reader
            .read_file_range(id.clone(), i * chunk, chunk as u32)
            .unwrap();
        assert!(
            restored == source.read(i * chunk, chunk as u32).unwrap(),
            "chunk {i}"
        );
    }
    println!(
        "source_bytes={} changed_bytes={} PUT_bodies={} log_bodies={} reused_chunks=99/100 ratio={:.6}% (MemoryRemote actual bodies, not HTTP/TLS framing)",
        source.size,
        chunk,
        bodies,
        logs,
        (bodies + logs) as f64 / source.size as f64 * 100.0
    );
}
