//! Tape of every `Remote` call Core makes for a delta overwrite, with the same
//! two faults as `q1_delta_scale`. It is the request list the in-memory HTTP/2
//! framing measurement in `ssync-net` replays; it measures no transport itself.
use super::{
    SECRETS, TOKEN, URL, Vault,
    adaptive_writer::{Generated, info, send},
};
use ssync_core::WriterOptions;
use ssync_format::{blob::CHUNK_V2_OVERHEAD, verify_blob_id};
use ssync_net::CallKind;
use ssync_net::{
    BatchFetchResult, BatchPutResult, BlobId, CheckpointTuple, LogPage, MemoryRemote, PutOutcome,
    RecordId, Remote, RemoteError, RemoteResult, ServerHealth, ServerStats, StorageFeatures,
    VaultHeader,
};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct State {
    ops: Vec<String>,
    blobs: HashSet<BlobId>,
    reject_next_blob: bool,
    lose_next_append_ack: bool,
}

/// Vault header and log live in a `MemoryRemote`; blob bodies are verified and dropped.
#[derive(Clone)]
struct Tape(MemoryRemote, Arc<Mutex<State>>);

impl Tape {
    fn note<T>(&self, op: String, result: RemoteResult<T>) -> RemoteResult<T> {
        let outcome = if result.is_ok() { "ok" } else { "lost" };
        self.1.lock().unwrap().ops.push(format!("{op} {outcome}"));
        result
    }
}

impl Remote for Tape {
    fn stats(&self) -> RemoteResult<ServerStats> {
        self.note("stats".into(), self.0.stats())
    }
    fn health(&self) -> RemoteResult<ServerHealth> {
        self.note("health".into(), self.0.health())
    }
    fn put_blobs_batch(&self, _: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
        panic!("unexpected batch PUT")
    }
    fn fetch_blobs_batch(&self, _: &[BlobId]) -> RemoteResult<BatchFetchResult> {
        panic!("unexpected batch fetch")
    }
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> RemoteResult<PutOutcome> {
        verify_blob_id(bytes, id).map_err(|_| RemoteError::HashMismatch)?;
        let result = {
            let mut state = self.1.lock().unwrap();
            if std::mem::take(&mut state.reject_next_blob) {
                Err(RemoteError::Network("injected before blob storage".into()))
            } else if state.blobs.insert(*id) {
                Ok(PutOutcome::Created)
            } else {
                Ok(PutOutcome::AlreadyPresent)
            }
        };
        self.note(format!("put_blob body={}", bytes.len()), result)
    }
    fn get_blob(&self, _: &BlobId) -> RemoteResult<Vec<u8>> {
        panic!("unexpected blob GET")
    }
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        let present = self.1.lock().unwrap().blobs.contains(id);
        self.note(format!("has_blob present={present}"), Ok(present))
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        let missing: Vec<_> = {
            let state = self.1.lock().unwrap();
            ids.iter()
                .filter(|id| !state.blobs.contains(*id))
                .copied()
                .collect()
        };
        self.note(
            format!("missing_blobs ids={} missing={}", ids.len(), missing.len()),
            Ok(missing),
        )
    }
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        let vault = self.0.get_vault();
        let body = vault
            .as_ref()
            .map_or(0, |v| v.as_ref().map_or(0, |v| v.bytes.len()));
        self.note(format!("get_vault body={body}"), vault)
    }
    fn create_vault(&self, _: &[u8]) -> RemoteResult<()> {
        panic!("unexpected vault creation")
    }
    fn replace_vault(&self, _: &[u8], _: &str) -> RemoteResult<()> {
        panic!("unexpected vault replacement")
    }
    fn append_log(&self, id: &RecordId, bytes: &[u8], expect: Option<u64>) -> RemoteResult<u64> {
        let mut result = self.0.append_log(id, bytes, expect);
        if result.is_ok() && std::mem::take(&mut self.1.lock().unwrap().lose_next_append_ack) {
            result = Err(RemoteError::Network("injected after log storage".into()));
        }
        self.note(
            format!("append_log body={} expect={expect:?}", bytes.len()),
            result,
        )
    }
    fn read_log(&self, after: u64, limit: u32, max_bytes: u64) -> RemoteResult<LogPage> {
        let page = self.0.read_log(after, limit, max_bytes);
        let (entries, bytes) = page.as_ref().map_or((0, 0), |page| {
            (
                page.entries.len(),
                page.entries.iter().map(|e| e.payload.len()).sum::<usize>(),
            )
        });
        self.note(
            format!(
                "read_log after={after} limit={limit} max_bytes={max_bytes} entries={entries} body={bytes}"
            ),
            page,
        )
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.note("log_head".into(), self.0.log_head())
    }
    fn wait_log(&self, _: u64, _: u32) -> RemoteResult<u64> {
        panic!("unexpected log wait")
    }
    fn storage_features(&self) -> RemoteResult<StorageFeatures> {
        self.note("storage_features".into(), self.0.storage_features())
    }
    fn get_checkpoint(&self) -> RemoteResult<Option<CheckpointTuple>> {
        self.note("get_checkpoint".into(), self.0.get_checkpoint())
    }
    fn put_checkpoint(
        &self,
        _: &[u8],
        _: u64,
        _: &str,
        _: &str,
        _: Option<&str>,
    ) -> RemoteResult<String> {
        panic!("unexpected checkpoint PUT")
    }
}

/// Runs a baseline upload, then the faulted overwrite, and checks the
/// overwrite's complete call list (consecutive repeats folded as `N x call`).
fn overwrite_tape(chunks: u64, chunk: u64, edited: u64) {
    let memory = MemoryRemote::new();
    memory.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();
    let tape = Tape(memory, Arc::default());
    let tmp = tempfile::tempdir().unwrap();
    let vault = Vault::open_with_remote(
        tmp.path().join("data").to_str().unwrap().into(),
        tmp.path().join("cache").to_str().unwrap().into(),
        Box::new(tape.clone()),
    )
    .unwrap();
    vault
        .configure(URL.into(), TOKEN.into(), "device".into())
        .unwrap();
    vault
        .unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    vault
        .set_writer_options(WriterOptions {
            compression: false,
            delta: true,
        })
        .unwrap();
    vault.set_cdc_chunking(false).unwrap();
    let mut source = Generated {
        size: chunks * chunk,
        edit_chunks: 0,
        chunk,
    };
    let id = send(&vault, "delta-ops.bin", &source);
    let before = info(&vault, &id);
    assert_eq!(before.chunk_size as u64, chunk);
    {
        let mut state = tape.1.lock().unwrap();
        assert_eq!(state.blobs.len() as u64, chunks);
        state.ops.clear();
        state.reject_next_blob = true;
        state.lose_next_append_ack = true;
    }
    source.edit_chunks = edited;
    assert_eq!(send(&vault, "delta-ops.bin", &source), id);
    let after = info(&vault, &id);
    for i in 0..chunks {
        assert_eq!(before.chunk_id(i) != after.chunk_id(i), i < edited);
    }
    let state = tape.1.lock().unwrap();
    assert!(!state.reject_next_blob && !state.lose_next_append_ack);
    assert_eq!(state.blobs.len() as u64, chunks + edited);
    // Nothing reached the wrapped remote except through a taped call.
    for kind in [
        CallKind::Health,
        CallKind::Features,
        CallKind::GetCheckpoint,
    ] {
        assert_eq!(tape.0.call_count(kind), 0, "{kind:?}");
    }
    let header = SECRETS.0.to_json().unwrap().len();
    let frame = tape.0.read_log(1, 1, 1 << 20).unwrap().entries[0]
        .payload
        .len();
    let blob = chunk as usize + CHUNK_V2_OVERHEAD;
    let page = "limit=4096 max_bytes=8388608";
    let sync = |after: u64, entries: u64, body: usize| {
        [
            format!("1 x get_vault body={header} ok"),
            format!("1 x read_log after={after} {page} entries={entries} body={body} ok"),
        ]
    };
    let mut expected = Vec::new();
    expected.extend(sync(1, 0, 0));
    expected.push(format!("1 x put_blob body={blob} lost"));
    expected.push(format!("{edited} x put_blob body={blob} ok"));
    expected.extend(sync(1, 0, 0));
    expected.push("1 x stats ok".into());
    expected.push(format!("1 x append_log body={frame} expect=Some(1) lost"));
    expected.push(format!("1 x append_log body={frame} expect=Some(1) ok"));
    expected.extend(sync(1, 1, frame));
    let mut folded: Vec<(usize, &String)> = Vec::new();
    for op in &state.ops {
        match folded.last_mut() {
            Some((n, last)) if *last == op => *n += 1,
            _ => folded.push((1, op)),
        }
    }
    let folded: Vec<_> = folded
        .into_iter()
        .map(|(n, op)| format!("{n} x {op}"))
        .collect();
    println!("{}", folded.join("\n"));
    assert_eq!(folded, expected);
}

#[test]
fn small_overwrite_remote_call_tape() {
    overwrite_tape(8, 4 << 20, 1);
}

/// The 8 MiB tier `q1_delta_scale` uses: the call list does not grow with the
/// file's chunk count, only the PUT count follows the edited chunks.
#[test]
#[ignore = "1 GiB generated source; run explicitly with --release --ignored"]
fn eight_mib_tier_overwrite_remote_call_tape() {
    overwrite_tape(128, 8 << 20, 2);
}
