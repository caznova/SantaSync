use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use ssync_format::{
    Hash, ROOT_ID, VaultHeader, blob::WRITER_CHUNK_SIZE_8M, blob::open_file_chunk, open_record,
    record::op, verify_blob_id,
};
use ssync_net::{
    LogEntry, LogPage, PutOutcome, RecordId, Remote, RemoteError, RemoteResult, ServerStats,
};
use ssync_writer::{Error, ImportOptions, SingleAttemptRemote, Writer};

const SIZE: u64 = 10 << 30;
const CHUNK: usize = WRITER_CHUNK_SIZE_8M as usize;
const CHUNKS: usize = SIZE as usize / CHUNK;
const CUT: &str = "q1 injected interruption before last PUT was stored";

#[derive(Default)]
struct Trace {
    puts: Vec<Hash>,
    acknowledged: Vec<Hash>,
    missing: Vec<(Vec<Hash>, Vec<Hash>)>,
    heads: usize,
    appends: usize,
}

struct FilePeer<'a> {
    root: &'a Path,
    cut_after: Option<usize>,
    trace: Mutex<Trace>,
}

fn hex(id: &[u8]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

fn disk<T>(result: std::io::Result<T>) -> RemoteResult<T> {
    result.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            RemoteError::NotFound
        } else {
            RemoteError::Protocol(format!("fixture disk I/O: {:?}", e.kind()))
        }
    })
}

fn create_file(path: &Path, parts: &[&[u8]]) -> RemoteResult<()> {
    let mut file = disk(OpenOptions::new().write(true).create_new(true).open(path))?;
    for part in parts {
        disk(file.write_all(part))?;
    }
    disk(file.sync_all())
}

impl<'a> FilePeer<'a> {
    fn open(root: &'a Path, cut_after: Option<usize>) -> Self {
        Self {
            root,
            cut_after,
            trace: Mutex::default(),
        }
    }

    fn blob(&self, id: &Hash) -> PathBuf {
        self.root.join("blobs").join(hex(id))
    }

    fn entry(&self) -> RemoteResult<Option<LogEntry>> {
        let bytes = match disk(fs::read(self.root.join("record"))) {
            Ok(bytes) => bytes,
            Err(RemoteError::NotFound) => return Ok(None),
            Err(e) => return Err(e),
        };
        let (id, payload) = bytes.split_at(std::mem::size_of::<RecordId>());
        Ok(Some(LogEntry {
            seq: 1,
            record_id: id.try_into().unwrap(),
            payload: payload.to_vec(),
        }))
    }

    fn stored(&self) -> BTreeSet<String> {
        fs::read_dir(self.root.join("blobs"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    fn take_trace(&self) -> Trace {
        std::mem::take(&mut *self.trace.lock().unwrap())
    }
}

impl SingleAttemptRemote for FilePeer<'_> {}

impl Remote for FilePeer<'_> {
    fn stats(&self) -> RemoteResult<ServerStats> {
        panic!("unexpected stats request")
    }

    fn put_blob(&self, id: &Hash, bytes: &[u8]) -> RemoteResult<PutOutcome> {
        let mut trace = self.trace.lock().unwrap();
        trace.puts.push(*id);
        if self.cut_after == Some(trace.acknowledged.len()) {
            return Err(RemoteError::Network(CUT.into()));
        }
        verify_blob_id(bytes, id).map_err(|_| RemoteError::HashMismatch)?;
        let path = self.blob(id);
        let outcome = if disk(path.try_exists())? {
            PutOutcome::AlreadyPresent
        } else {
            create_file(&path, &[bytes])?;
            PutOutcome::Created
        };
        trace.acknowledged.push(*id);
        Ok(outcome)
    }

    fn get_blob(&self, id: &Hash) -> RemoteResult<Vec<u8>> {
        let blob = disk(fs::read(self.blob(id)))?;
        verify_blob_id(&blob, id).map_err(|_| RemoteError::HashMismatch)?;
        Ok(blob)
    }

    fn has_blob(&self, id: &Hash) -> RemoteResult<bool> {
        self.trace.lock().unwrap().heads += 1;
        disk(self.blob(id).try_exists())
    }

    fn missing_blobs(&self, ids: &[Hash]) -> RemoteResult<Vec<Hash>> {
        let mut missing = Vec::new();
        for id in ids {
            if !disk(self.blob(id).try_exists())? {
                missing.push(*id);
            }
        }
        self.trace
            .lock()
            .unwrap()
            .missing
            .push((ids.to_vec(), missing.clone()));
        Ok(missing)
    }

    fn get_vault(&self) -> RemoteResult<Option<ssync_net::VaultHeader>> {
        match disk(fs::read(self.root.join("header"))) {
            Ok(bytes) => Ok(Some(ssync_net::VaultHeader {
                etag: blake3::hash(&bytes).to_hex().to_string(),
                bytes,
            })),
            Err(RemoteError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn create_vault(&self, bytes: &[u8]) -> RemoteResult<()> {
        create_file(&self.root.join("header"), &[bytes])
    }

    fn replace_vault(&self, _: &[u8], _: &str) -> RemoteResult<()> {
        panic!("unexpected vault replacement")
    }

    fn append_log(&self, id: &RecordId, bytes: &[u8], expect: Option<u64>) -> RemoteResult<u64> {
        let mut trace = self.trace.lock().unwrap();
        trace.appends += 1;
        let entry = self.entry()?;
        if let Some(e) = &entry
            && e.record_id == *id
        {
            return if e.payload == bytes {
                Ok(e.seq)
            } else {
                Err(RemoteError::RecordIdConflict)
            };
        }
        let head = u64::from(entry.is_some());
        if expect.is_some_and(|n| n != head) {
            return Err(RemoteError::HeadMismatch { head });
        }
        assert_eq!(head, 0, "fixture only supports one append");
        create_file(&self.root.join("record"), &[id, bytes])?;
        Ok(1)
    }

    fn read_log(&self, after: u64, limit: u32, _: u64) -> RemoteResult<LogPage> {
        let entry = self.entry()?;
        Ok(LogPage {
            head_seq: u64::from(entry.is_some()),
            entries: entry
                .into_iter()
                .filter(|e| e.seq > after && limit > 0)
                .collect(),
        })
    }

    fn log_head(&self) -> RemoteResult<u64> {
        Ok(u64::from(self.entry()?.is_some()))
    }

    fn wait_log(&self, _: u64, _: u32) -> RemoteResult<u64> {
        panic!("unexpected log wait")
    }
}

#[test]
#[ignore = "allocates >20 GiB of local scratch I/O; use the bounded Q1 runner"]
fn import_10gib_interrupt_resume() {
    let scratch = PathBuf::from(std::env::var_os("SSYNC_Q1_SCRATCH").unwrap());
    let info = fs::symlink_metadata(&scratch).unwrap();
    assert!(scratch.is_absolute() && info.is_dir());
    assert_eq!(info.permissions().mode() & 0o777, 0o700);
    let run = tempfile::tempdir_in(scratch).unwrap();
    let src = run.path().join("source");
    let state = run.path().join("state");
    let store = run.path().join("peer");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&state).unwrap();
    fs::create_dir_all(store.join("blobs")).unwrap();
    let started = Instant::now();
    let source = src.join("material.bin");
    let mut source_file = File::create_new(&source).unwrap();
    let mut generator = blake3::Hasher::new();
    generator.update(b"sSync Q1 material fixture");
    let mut generator = generator.finalize_xof();
    let mut buffer = vec![0; CHUNK];
    for _ in 0..CHUNKS {
        generator.fill(&mut buffer);
        source_file.write_all(&buffer).unwrap();
    }
    source_file.sync_all().unwrap();
    assert_eq!(source_file.metadata().unwrap().len(), SIZE);
    drop(source_file);
    println!(
        "source_bytes={SIZE} generation_seconds={:.3}",
        started.elapsed().as_secs_f64()
    );

    let (header, master, recovery) = VaultHeader::create("disposable fixture").unwrap();
    let options = ImportOptions {
        jobs: 1,
        thumbnails: false,
        compression: false,
        ..Default::default()
    };
    let started = Instant::now();
    let first = FilePeer::open(&store, Some(CHUNKS - 1));
    first.create_vault(&header.to_json().unwrap()).unwrap();
    assert!(matches!(
        Writer::join_with_recovery_key(&first, &recovery)
            .unwrap()
            .import(&src, &state, &options, |_| {}),
        Err(Error::Remote(RemoteError::Network(reason))) if reason == CUT
    ));
    let first_trace = first.take_trace();
    let acknowledged: BTreeSet<_> = first_trace.acknowledged.iter().copied().collect();
    let cut_head = first.log_head().unwrap();
    assert_eq!(cut_head, 0);
    assert_eq!(first_trace.appends, 0);
    assert!(first_trace.missing.is_empty());
    assert_eq!(first_trace.heads, 0);
    assert_eq!(first_trace.puts.len(), CHUNKS);
    assert_eq!(first_trace.acknowledged.len(), CHUNKS - 1);
    assert_eq!(acknowledged.len(), CHUNKS - 1);
    let rejected = *first_trace.puts.last().unwrap();
    assert!(!acknowledged.contains(&rejected));
    assert_eq!(
        first.stored(),
        acknowledged.iter().map(|id| hex(id)).collect()
    );
    drop(first);

    let journaled: Vec<Hash> = {
        let key = master.local_key();
        let db = rusqlite::Connection::open(state.join("writer.db")).unwrap();
        db.execute_batch(&format!(
            "PRAGMA key = \"x'{}'\"; PRAGMA temp_store=MEMORY;",
            hex(key.as_bytes())
        ))
        .unwrap();
        let imported: u64 = db
            .query_row("SELECT count(*) FROM imported", [], |row| row.get(0))
            .unwrap();
        assert_eq!(imported, 0);
        let mut query = db
            .prepare("SELECT idx, blob FROM chunks WHERE idx >= 0 ORDER BY idx")
            .unwrap();
        query
            .query_map([], |row| Ok((row.get::<_, usize>(0)?, row.get(1)?)))
            .unwrap()
            .enumerate()
            .map(|(index, row)| {
                let (actual, id) = row.unwrap();
                assert_eq!(actual, index);
                id
            })
            .collect()
    };
    assert_eq!(journaled, first_trace.puts);
    println!(
        "cut_put_attempts={} cut_acknowledged={} cut_staged={} cut_append_attempts={} cut_head={cut_head} cut_seconds={:.3}",
        first_trace.puts.len(),
        acknowledged.len(),
        journaled.len(),
        first_trace.appends,
        started.elapsed().as_secs_f64(),
    );

    let started = Instant::now();
    let second = FilePeer::open(&store, None);
    let report = Writer::join_with_recovery_key(&second, &recovery)
        .unwrap()
        .import(&src, &state, &options, |_| {})
        .unwrap();
    assert!(report.is_success() && report.warnings.is_empty());
    assert_eq!(report.imported_files, 1);
    let resumed = second.take_trace();
    assert_eq!(resumed.heads, 0);
    assert_eq!(resumed.missing.len(), 1);
    let (requested, missing) = &resumed.missing[0];
    assert_eq!(requested.len(), journaled.len());
    assert_eq!(
        requested.iter().collect::<BTreeSet<_>>(),
        journaled.iter().collect()
    );
    assert_eq!(*missing, [rejected]);
    assert_eq!(resumed.puts.len(), 1);
    assert_eq!(resumed.acknowledged, resumed.puts);
    let replacement = resumed.puts[0];
    assert_ne!(replacement, rejected);
    assert!(!acknowledged.contains(&replacement));
    assert_eq!(resumed.appends, 1);
    let final_head = second.log_head().unwrap();
    assert_eq!(final_head, 1);
    let resume_seconds = started.elapsed().as_secs_f64();
    drop(second);

    let started = Instant::now();
    let reader = FilePeer::open(&store, None);
    let wire = reader.get_vault().unwrap().unwrap();
    let read_header = VaultHeader::from_json(&wire.bytes).unwrap();
    let log_key = read_header
        .open_with_recovery_key(&recovery)
        .unwrap()
        .log_key();
    let page = reader.read_log(0, 2, 4 << 20).unwrap();
    assert_eq!(page.head_seq, 1);
    let [entry] = page.entries.as_slice() else {
        panic!("expected one record")
    };
    assert_eq!(entry.seq, 1);
    let record = open_record(
        &log_key,
        read_header.vault_id(),
        &entry.record_id,
        &entry.payload,
    )
    .unwrap();
    let [op] = record.ops.as_slice() else {
        panic!("expected one operation")
    };
    let Some(op::Kind::Put(put)) = &op.kind else {
        panic!("expected file put")
    };
    assert_eq!(put.name, "material.bin");
    assert_eq!(put.parent_id, ROOT_ID);
    let file = put.file.as_ref().unwrap();
    assert_eq!(file.size, SIZE);
    assert_eq!(file.chunk_size, WRITER_CHUNK_SIZE_8M);
    assert_eq!(file.chunk_id_count(), CHUNKS);
    let mut source = BufReader::new(File::open(source).unwrap());
    let mut digest = blake3::Hasher::new();
    let mut verified = 0;
    let mut reused = 0;
    let mut referenced = BTreeSet::new();
    for index in 0..CHUNKS as u64 {
        let id = file.chunk_id(index).unwrap();
        if index < CHUNKS as u64 - 1 {
            assert_eq!(id, journaled[index as usize]);
            reused += usize::from(acknowledged.contains(&id));
        } else {
            assert_eq!(id, replacement);
        }
        assert!(referenced.insert(hex(&id)));
        let blob = reader.get_blob(&id).unwrap();
        let plain = open_file_chunk(file, read_header.vault_id(), index, &blob).unwrap();
        assert_eq!(plain.len(), CHUNK);
        source.read_exact(&mut buffer).unwrap();
        assert!(buffer == plain, "byte mismatch in chunk {index}");
        digest.update(&buffer);
        verified += plain.len() as u64;
    }
    assert_eq!(source.read(&mut [0]).unwrap(), 0);
    assert_eq!(verified, SIZE);
    assert_eq!(digest.finalize().as_bytes().as_slice(), file.content_hash);
    assert_eq!(reused, acknowledged.len());
    let stored = reader.stored();
    assert_eq!(stored, referenced);
    println!(
        "resume_missing_calls={} resume_requested={} resume_missing={} resume_head_probes={} resume_puts={} resume_append_attempts={} final_head={final_head} acknowledged_reused={reused} resume_seconds={resume_seconds:.3}",
        resumed.missing.len(),
        requested.len(),
        missing.len(),
        resumed.heads,
        resumed.puts.len(),
        resumed.appends,
    );
    println!(
        "verified_bytes={verified} verified_chunks={} peer_blobs={} absent_references=0 excess_blobs=0 verify_seconds={:.3}",
        file.chunk_id_count(),
        stored.len(),
        started.elapsed().as_secs_f64(),
    );
    run.close().unwrap();
}
