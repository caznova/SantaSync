use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::Once;

use ssync_format::record::{MAX_RECORD_PLAINTEXT, op};
use ssync_format::{
    Hash, Id, LogRecord, NodeKind, Op, PutNode, ROOT_ID, VaultHeader, open_record, random_id,
    seal_record,
};
use ssync_net::{CallKind, HttpRemote, MemoryRemote, Remote, RemoteError, RemoteResult};
use ssync_testserver::{Disconnect, TEST_TOKEN, TestServer};
use ssync_writer::{Error, ImportOptions};
use tempfile::tempdir;

use super::{opts, support::*};

#[path = "../../../ssync-format/tests/support/peer_record.rs"]
mod peer_record;

fn append(remote: &MemoryRemote, counter: u64, ops: Vec<Op>) -> u64 {
    append_with(remote, counter, ops, |key, vault, id, rec| {
        seal_record(key, vault, id, rec).unwrap()
    })
}

fn append_with(
    remote: &MemoryRemote,
    counter: u64,
    ops: Vec<Op>,
    frame: impl FnOnce(&ssync_format::LogKey, &Id, &Id, &LogRecord) -> Vec<u8>,
) -> u64 {
    let fx = fixture();
    let id = random_id().unwrap();
    let key = fx
        .header
        .open_with_recovery_key(&fx.recovery)
        .unwrap()
        .log_key();
    let bytes = frame(
        &key,
        fx.header.vault_id(),
        &id,
        &LogRecord {
            device_id: vec![51; 16],
            device_counter: counter,
            ops,
            ..Default::default()
        },
    );
    remote.append_log(&id, &bytes, None).unwrap()
}
fn folder(id: Id, parent: Id, name: &str) -> Op {
    Op::put(PutNode {
        id: id.to_vec(),
        parent_id: parent.to_vec(),
        name: name.into(),
        kind: NodeKind::Dir as i32,
        ..Default::default()
    })
}

/// Reach the durable prepare transaction without delivering the POST.
fn interrupt_before_post(r: &MemoryRemote, src: &Path, state: &Path) {
    let cut = std::sync::atomic::AtomicBool::new(false);
    let result = writer(r).import(src, state, &opts(), |p| {
        if p.files_done == 1 && !cut.swap(true, std::sync::atomic::Ordering::SeqCst) {
            r.fail_after(0, 1, RemoteError::Network("before POST".into()));
        }
    });
    assert!(matches!(
        result,
        Err(Error::Remote(RemoteError::Network(_)))
    ));
    assert_eq!(r.log_head().unwrap(), 0);
}

#[test]
fn an_absent_record_is_never_sent_again_even_when_every_blob_exists() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("photo", b"original")]);
    interrupt_before_post(&r, src.path(), state.path());
    let id: Id = writer_db(state.path())
        .query_row("SELECT id FROM pending", [], |r| r.get(0))
        .unwrap();
    assert!(
        writer(&r)
            .import(src.path(), state.path(), &opts(), |_| {})
            .unwrap()
            .is_success()
    );
    let entries = r.read_log(0, 10, 1 << 20).unwrap().entries;
    assert_eq!(entries.len(), 1);
    assert_ne!(entries[0].record_id, id);
}

#[test]
fn single_chunk_identity_across_interrupted_append() {
    let corpus = [
        ("a.bin", b"alpha".as_slice()),
        ("b.bin", b"bravo".as_slice()),
        ("c.bin", b"charlie".as_slice()),
        ("d.bin", b"delta".as_slice()),
        ("e.bin", b"echo".as_slice()),
        ("f.bin", b"foxtrot".as_slice()),
    ];
    let n = corpus.len();
    let hex = |hash: Hash| blake3::Hash::from_bytes(hash).to_hex();
    let mut missing_referenced = Vec::new();
    let mut excess_unreferenced = Vec::new();
    let mut identity_changes = Vec::new();
    for jobs in [1, 4] {
        for (label, point, cut_head) in [
            ("post-not-dispatched", Disconnect::BeforeDispatch, 0),
            ("post-landed-reply-lost", Disconnect::AfterDispatch, 1),
        ] {
            let case = format!("{label}/jobs={jobs}");
            let peer = TestServer::start().unwrap();
            let store = peer.store();
            let src = tempdir().unwrap();
            let state = tempdir().unwrap();
            put_files(src.path(), &corpus);
            let options = ImportOptions { jobs, ..opts() };
            let recovery = {
                let remote = HttpRemote::new(peer.url(), TEST_TOKEN).unwrap();
                let (writer, recovery) = ssync_writer::Writer::create(&remote, "test").unwrap();
                let armed = Once::new();
                let result = writer.import(src.path(), state.path(), &options, |p| {
                    if p.files_done == n as u64 {
                        armed.call_once(|| {
                            assert_eq!(p.files_acked, 0);
                            assert_eq!(store.call_count(CallKind::PutBlob), n);
                            assert_eq!(store.blob_ids().len(), n);
                            peer.disconnect_once(point);
                        });
                    }
                });
                assert!(armed.is_completed(), "{case}: cut not armed");
                assert!(
                    matches!(result, Err(Error::Remote(RemoteError::Network(_)))),
                    "{case}: {result:?}"
                );
                assert_eq!(store.log_head().unwrap(), cut_head, "{case}: cut head");
                recovery
            };

            let resumed = HttpRemote::new(peer.url(), TEST_TOKEN).unwrap();
            let header =
                VaultHeader::from_json(&resumed.get_vault().unwrap().unwrap().bytes).unwrap();
            let master = header.open_with_recovery_key(&recovery).unwrap();
            let key = master.local_key();
            let key_hex = hex(*key.as_bytes());
            let db = rusqlite::Connection::open_with_flags(
                state.path().join("writer.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            db.execute_batch(&format!("PRAGMA key = \"x'{key_hex}'\";"))
                .unwrap();
            let pending: Id = db
                .query_row("SELECT id FROM pending", [], |r| r.get(0))
                .unwrap();
            let count = |sql| db.query_row(sql, [], |r| r.get::<_, usize>(0)).unwrap();
            assert_eq!(count("SELECT count(*) FROM pending"), 1);
            assert_eq!(count("SELECT count(*) FROM imported"), 0);
            let mut query = db
                .prepare(
                    "SELECT path,idx,digest,blob FROM chunks JOIN sources ON sources.id=chunks.src",
                )
                .unwrap();
            let mut staged = BTreeMap::new();
            for row in query
                .query_map([], |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Hash>(2)?,
                        r.get::<_, Hash>(3)?,
                    ))
                })
                .unwrap()
            {
                let (path, idx, digest, id) = row.unwrap();
                let name = Path::new(std::str::from_utf8(&path).unwrap())
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                assert_eq!(idx, 0, "{case}/{name}: single chunk and no thumbnail");
                assert!(staged.insert(name, (digest, id)).is_none());
            }
            drop(query);
            drop(db);
            let stored_at_cut: BTreeSet<_> = store.blob_ids().into_iter().collect();
            let staged_ids: BTreeSet<_> = staged.values().map(|&(_, id)| id).collect();
            assert_eq!(staged.len(), n);
            assert_eq!(staged_ids, stored_at_cut, "{case}: staged vs stored at cut");
            for (name, bytes) in corpus {
                assert_eq!(
                    staged[name].0,
                    *blake3::hash(bytes).as_bytes(),
                    "{case}/{name}: staged plaintext digest"
                );
            }

            let report = ssync_writer::Writer::join_with_recovery_key(&resumed, &recovery)
                .unwrap()
                .import(src.path(), state.path(), &options, |_| {})
                .unwrap();
            let fresh = HttpRemote::new(peer.url(), TEST_TOKEN).unwrap();
            let header =
                VaultHeader::from_json(&fresh.get_vault().unwrap().unwrap().bytes).unwrap();
            let log_key = header.open_with_recovery_key(&recovery).unwrap().log_key();
            let page = fresh.read_log(0, 16, 1 << 20).unwrap();
            assert_eq!(
                (page.head_seq, page.entries.len()),
                (1, 1),
                "{case}: final log"
            );
            let entry = &page.entries[0];
            assert_eq!(entry.seq, 1);
            let record = open_record(
                &log_key,
                header.vault_id(),
                &entry.record_id,
                &entry.payload,
            )
            .unwrap();
            let mut referenced = BTreeMap::new();
            for op in record.ops {
                let Some(op::Kind::Put(put)) = op.kind else {
                    panic!("{case}: unexpected op")
                };
                let file = put.file.unwrap();
                assert_eq!(put.parent_id, ROOT_ID);
                assert!(file.thumb.is_none());
                assert_eq!(file.chunk_id_count(), 1);
                assert!(
                    referenced
                        .insert(
                            put.name,
                            (
                                Hash::try_from(file.content_hash.as_slice()).unwrap(),
                                file.chunk_id(0).unwrap()
                            )
                        )
                        .is_none()
                );
            }
            let referenced_ids: BTreeSet<_> = referenced.values().map(|&(_, id)| id).collect();
            let stored: BTreeSet<_> = store.blob_ids().into_iter().collect();
            let missing: Vec<_> = referenced_ids
                .difference(&stored)
                .copied()
                .map(hex)
                .collect();
            let excess: Vec<_> = stored
                .difference(&referenced_ids)
                .copied()
                .map(hex)
                .collect();
            eprintln!(
                "{case}: cut_head={cut_head} pending={pending:02x?} final={:02x?} staged={} stored_at_cut={} referenced={} stored={} put_calls={} missing_referenced={} {missing:?} excess_unreferenced={} {excess:?}",
                entry.record_id,
                staged_ids.len(),
                stored_at_cut.len(),
                referenced_ids.len(),
                stored.len(),
                store.call_count(CallKind::PutBlob),
                missing.len(),
                excess.len()
            );
            for (name, (digest, id)) in &staged {
                let final_id = referenced.get(name).map(|&(_, id)| hex(id));
                eprintln!(
                    "{case}/{name}: digest={} staged={} final={final_id:?} staged_stored_at_cut={} staged_stored_final={}",
                    hex(*digest),
                    hex(*id),
                    stored_at_cut.contains(id),
                    stored.contains(id)
                );
            }
            if !missing.is_empty() {
                missing_referenced.push(format!("{case}: {missing:?}"));
            }
            if !excess.is_empty() {
                excess_unreferenced.push(format!("{case}: {excess:?}"));
            }
            if referenced != staged {
                identity_changes.push(case.clone());
            }
            assert!(report.is_success(), "{case}: {report:?}");
            assert_eq!(report.imported_files + report.unchanged_files, n as u64);
            assert_eq!(
                entry.record_id == pending,
                cut_head == 1,
                "{case}: pending record reuse"
            );
        }
    }
    assert!(
        missing_referenced.is_empty(),
        "missing-referenced: {missing_referenced:?}"
    );
    assert!(
        excess_unreferenced.is_empty(),
        "excess-unreferenced: {excess_unreferenced:?}"
    );
    assert!(
        identity_changes.is_empty(),
        "staged vs authenticated (digest, ID) changed: {identity_changes:?}"
    );
}

type AppendHook =
    Box<dyn FnMut(&MemoryRemote, &Id, &[u8], Option<u64>) -> RemoteResult<u64> + Send>;

struct Hooked {
    r: MemoryRemote,
    append: std::sync::Mutex<Option<AppendHook>>,
    missing: std::sync::Mutex<Vec<Vec<Hash>>>,
    missing_error: Option<RemoteError>,
}
impl Hooked {
    fn new(r: &MemoryRemote) -> Self {
        Self {
            r: r.clone(),
            append: Default::default(),
            missing: Default::default(),
            missing_error: None,
        }
    }
    fn hook(self, f: AppendHook) -> Self {
        *self.append.lock().unwrap() = Some(f);
        self
    }
}
impl ssync_writer::SingleAttemptRemote for Hooked {}
impl Remote for Hooked {
    fn stats(&self) -> RemoteResult<ssync_net::ServerStats> {
        self.r.stats()
    }
    fn put_blob(&self, id: &Hash, b: &[u8]) -> RemoteResult<ssync_net::PutOutcome> {
        self.r.put_blob(id, b)
    }
    fn get_blob(&self, id: &Hash) -> RemoteResult<Vec<u8>> {
        self.r.get_blob(id)
    }
    fn has_blob(&self, id: &Hash) -> RemoteResult<bool> {
        self.r.has_blob(id)
    }
    fn missing_blobs(&self, ids: &[Hash]) -> RemoteResult<Vec<Hash>> {
        self.missing.lock().unwrap().push(ids.to_vec());
        match &self.missing_error {
            Some(error) => Err(error.clone()),
            None => self.r.missing_blobs(ids),
        }
    }
    fn get_vault(&self) -> RemoteResult<Option<ssync_net::VaultHeader>> {
        self.r.get_vault()
    }
    fn create_vault(&self, b: &[u8]) -> RemoteResult<()> {
        self.r.create_vault(b)
    }
    fn replace_vault(&self, b: &[u8], tag: &str) -> RemoteResult<()> {
        self.r.replace_vault(b, tag)
    }
    fn append_log(&self, id: &Id, b: &[u8], head: Option<u64>) -> RemoteResult<u64> {
        match self.append.lock().unwrap().as_mut() {
            Some(f) => f(&self.r, id, b, head),
            None => self.r.append_log(id, b, head),
        }
    }
    fn read_log(&self, n: u64, l: u32, m: u64) -> RemoteResult<ssync_net::LogPage> {
        self.r.read_log(n, l, m)
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.r.log_head()
    }
    fn wait_log(&self, n: u64, t: u32) -> RemoteResult<u64> {
        self.r.wait_log(n, t)
    }
}
struct Stoppable<'a>(&'a Hooked, &'a ssync_net::TransportInterrupt);
impl ssync_writer::WriterTransport for Stoppable<'_> {
    fn requests(&self) -> &dyn Remote {
        self.0
    }
    fn commits(&self) -> &dyn ssync_writer::SingleAttemptRemote {
        self.0
    }
    fn import_interrupt(&self) -> Option<&ssync_net::TransportInterrupt> {
        Some(self.1)
    }
}

/// name -> (plaintext digest, blob id) for every staged single-chunk source.
fn staged_map(state: &Path) -> BTreeMap<String, (Hash, Hash)> {
    let db = writer_db(state);
    let mut q = db
        .prepare("SELECT path,idx,digest,blob FROM chunks JOIN sources ON sources.id=chunks.src")
        .unwrap();
    let mut out = BTreeMap::new();
    for row in q
        .query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Hash>(2)?,
                r.get::<_, Hash>(3)?,
            ))
        })
        .unwrap()
    {
        let (path, idx, digest, id) = row.unwrap();
        assert_eq!(idx, 0);
        let name = Path::new(std::str::from_utf8(&path).unwrap())
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(out.insert(name, (digest, id)).is_none());
    }
    out
}

/// name -> (content hash, chunk id) from every authenticated record of a fresh reader.
fn final_refs(r: &MemoryRemote) -> BTreeMap<String, (Hash, Hash)> {
    let mut out = BTreeMap::new();
    for (_, record) in records(r) {
        for op in record.ops {
            let Some(op::Kind::Put(put)) = op.kind else {
                panic!("unexpected op")
            };
            let Some(file) = put.file else { continue };
            assert_eq!(file.chunk_id_count(), 1);
            assert!(file.thumb.is_none());
            let entry = (
                Hash::try_from(file.content_hash.as_slice()).unwrap(),
                file.chunk_id(0).unwrap(),
            );
            assert!(out.insert(put.name, entry).is_none(), "file twice in log");
        }
    }
    out
}

#[test]
fn multi_file_resume_batches_staged_ids() {
    multi_file_resume(None);
}

#[test]
fn multi_file_resume_falls_back_when_missing_route_is_disabled() {
    multi_file_resume(Some(RemoteError::NotFound));
}

#[test]
fn multi_file_resume_propagates_missing_route_failure() {
    multi_file_resume(Some(RemoteError::Network("offline".into())));
}

fn multi_file_resume(missing_error: Option<RemoteError>) {
    const FILES: usize = 73;
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    for i in 0..FILES {
        fs::write(src.path().join(format!("file-{i:02}")), [i as u8]).unwrap();
    }
    let options = ImportOptions { jobs: 1, ..opts() };
    let initial = writer(&r);
    r.fail_after(FILES, 1, RemoteError::Network("cut before last PUT".into()));
    assert!(
        initial
            .import(src.path(), state.path(), &options, |_| {})
            .is_err()
    );
    assert_eq!(r.log_head().unwrap(), 0);
    let staged = staged_map(state.path());
    let ids: BTreeSet<_> = staged.values().map(|&(_, id)| id).collect();
    let present: BTreeSet<_> = r.blob_ids().into_iter().collect();
    assert_eq!(
        (staged.len(), ids.len(), present.len()),
        (FILES, FILES, FILES - 1)
    );
    assert!(present.is_subset(&ids));
    let heads = r.call_count(CallKind::HasBlob);
    let puts = r.call_count(CallKind::PutBlob);
    let mut peer = Hooked::new(&r);
    peer.missing_error = missing_error.clone();
    let resumed = writer(&peer).import(src.path(), state.path(), &options, |_| {});
    let head_delta = r.call_count(CallKind::HasBlob) - heads;
    assert_eq!(
        head_delta,
        if matches!(missing_error, Some(RemoteError::NotFound)) {
            FILES
        } else {
            0
        }
    );
    let requests = peer.missing.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.len(), FILES);
    assert!(request.len() <= ssync_net::MAX_MISSING_IDS);
    assert!(request.len() * 67 + 10 <= 1024 * 1024);
    assert_eq!(request.iter().copied().collect::<BTreeSet<_>>(), ids);
    let file_order: Vec<_> = staged.values().map(|&(_, id)| id).collect();
    assert_ne!(request, &file_order);
    if let Some(RemoteError::Network(message)) = missing_error {
        assert!(
            matches!(&resumed, Err(Error::Remote(RemoteError::Network(m))) if m == &message),
            "{resumed:?}"
        );
        assert_eq!(r.call_count(CallKind::PutBlob), puts);
        assert_eq!(r.log_head().unwrap(), 0);
        return;
    }
    let report = resumed.unwrap();
    assert!(report.is_success(), "{report:?}");
    assert_eq!(report.imported_files, FILES as u64);
    let confirmed = final_refs(&r);
    assert_eq!(confirmed.len(), FILES);
    for (name, &(digest, id)) in &staged {
        assert_eq!(confirmed[name].0, digest);
        if present.contains(&id) {
            assert_eq!(confirmed[name].1, id);
        }
    }
    assert_eq!(
        r.blob_ids().into_iter().collect::<BTreeSet<_>>(),
        confirmed.values().map(|&(_, id)| id).collect()
    );
    assert_eq!(r.call_count(CallKind::PutBlob) - puts, 1);
}

fn undo_marker(state: &Path) -> (u8, bool) {
    writer_db(state)
        .query_row(
            "SELECT undo_required, outstanding IS NOT NULL FROM installation",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

/// Q1 100k leg 1 shape: 16 workers, 64-file groups, a 1000-op record boundary inside the
/// last group, and an interruption after every PUT of that group but before the next append.
#[test]
fn sibling_stages_past_the_record_boundary_across_interrupted_append() {
    sibling_stage_recovery(16);
}

#[test]
fn sibling_stages_past_the_record_boundary_one_worker() {
    sibling_stage_recovery(1);
}

#[test]
fn sibling_stages_past_the_record_boundary_four_workers() {
    sibling_stage_recovery(4);
}

fn sibling_stage_recovery(jobs: usize) {
    const FILES: usize = 1016;
    let group = jobs * 4;
    let staged_at_cut = ((1000 / group + 1) * group).min(FILES);
    let names: Vec<String> = (0..FILES).map(|i| format!("f{i:05}.bin")).collect();
    let bodies: Vec<Vec<u8>> = (0..FILES)
        .map(|i| format!("body-{i:05}-{}", i * 7919).into_bytes())
        .collect();
    let corpus: Vec<(&str, &[u8])> = names
        .iter()
        .zip(&bodies)
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let hex = |h: Hash| blake3::Hash::from_bytes(h).to_hex().to_string();
    let options = ImportOptions { jobs, ..opts() };
    let replacement = vec![b'x'; bodies[1000].len()];
    let mut summary = Vec::new();
    for case in [
        "interrupt-before-post",
        "post-not-dispatched",
        "post-landed-reply-lost",
        "late-original-before-retry-post",
        "late-original-after-retry-post",
        "control-replaced-sibling",
        "control-put-fails-after-ack",
    ] {
        let r = server();
        let src = tempdir().unwrap();
        let state = tempdir().unwrap();
        let control = case == "control-put-fails-after-ack";
        let replaced_sibling = (case == "control-replaced-sibling").then_some(names[1000].as_str());
        let mut corpus = corpus.clone();
        let extra: Vec<(String, Vec<u8>)> = (FILES..1080)
            .map(|i| (format!("f{i:05}.bin"), format!("body-{i:05}").into_bytes()))
            .collect();
        if control {
            corpus.extend(extra.iter().map(|(n, b)| (n.as_str(), b.as_slice())));
        }
        let n = corpus.len();
        put_files(src.path(), &corpus);
        type HeldAppend = std::sync::Arc<std::sync::Mutex<Option<(Id, Vec<u8>, Option<u64>)>>>;
        let held: HeldAppend = Default::default();
        let stop = ssync_net::TransportInterrupt::new();
        let first = {
            let held = held.clone();
            let hook: AppendHook = match case {
                "post-not-dispatched" | "control-replaced-sibling" => {
                    Box::new(|_, _, _, _| Err(RemoteError::Network("cut".into())))
                }
                "post-landed-reply-lost" => Box::new(|r, id, b, h| {
                    r.append_log(id, b, h)?;
                    Err(RemoteError::Network("lost reply".into()))
                }),
                "late-original-before-retry-post" | "late-original-after-retry-post" => {
                    Box::new(move |_, id, b, h| {
                        *held.lock().unwrap() = Some((*id, b.to_vec(), h));
                        Err(RemoteError::Network("in flight".into()))
                    })
                }
                _ => Box::new(|r, id, b, h| r.append_log(id, b, h)),
            };
            Hooked::new(&r).hook(hook)
        };
        let armed = Once::new();
        let put_fail = Once::new();
        let result =
            writer(&Stoppable(&first, &stop)).import(src.path(), state.path(), &options, |p| {
                if case == "interrupt-before-post" && p.files_done == staged_at_cut as u64 {
                    armed.call_once(|| {
                        assert_eq!(p.files_acked, 0);
                        assert_eq!(r.call_count(CallKind::PutBlob), staged_at_cut);
                        stop.interrupt();
                    });
                }
                if control && p.files_acked == 1000 {
                    put_fail
                        .call_once(|| r.fail_after(0, 1, RemoteError::Network("put cut".into())));
                }
            });
        assert!(result.is_err(), "{case}: {result:?}");
        let head_cut = r.log_head().unwrap();
        let (marker, outstanding) = undo_marker(state.path());
        let staged_cut = staged_map(state.path());
        let stored_cut: BTreeSet<Hash> = r.blob_ids().into_iter().collect();
        let puts_cut = r.call_count(CallKind::PutBlob);
        if !control {
            let db = writer_db(state.path());
            let (receipts, siblings): (usize, usize) = db.query_row(
                "SELECT (SELECT count(*) FROM receipts), (SELECT count(*) FROM staging t WHERE NOT EXISTS (SELECT 1 FROM receipts r WHERE r.src=t.src))",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).unwrap();
            assert_eq!((receipts, siblings), (1000, staged_at_cut - 1000), "{case}");
        }
        if let Some(name) = replaced_sibling {
            let path = src.path().join(name);
            let old_time = path.metadata().unwrap().modified().unwrap();
            let new_path = src.path().join("replacement");
            fs::write(&new_path, &replacement).unwrap();
            fs::File::open(&new_path)
                .unwrap()
                .set_modified(old_time)
                .unwrap();
            fs::rename(new_path, path).unwrap();
            corpus[1000].1 = &replacement;
        }

        let second = {
            let held = held.clone();
            let mut delivered = false;
            let hook: AppendHook = match case {
                "late-original-before-retry-post" => Box::new(move |r, id, b, h| {
                    if !delivered {
                        delivered = true;
                        let (oid, ob, oh) = held.lock().unwrap().take().unwrap();
                        assert_eq!(r.append_log(&oid, &ob, oh).unwrap(), 1);
                    }
                    r.append_log(id, b, h)
                }),
                "late-original-after-retry-post" => Box::new(move |r, id, b, h| {
                    let result = r.append_log(id, b, h);
                    if !delivered {
                        delivered = true;
                        let (oid, ob, oh) = held.lock().unwrap().take().unwrap();
                        assert!(matches!(
                            r.append_log(&oid, &ob, oh),
                            Err(RemoteError::HeadMismatch { head: 1 })
                        ));
                    }
                    result
                }),
                _ => Box::new(|r, id, b, h| r.append_log(id, b, h)),
            };
            Hooked::new(&r).hook(hook)
        };
        let retry = writer(&second).import(src.path(), state.path(), &options, |_| {});
        let (runs, report) = if case == "late-original-before-retry-post" {
            assert!(matches!(
                retry,
                Err(Error::Remote(RemoteError::HeadMismatch { head: 1 }))
            ));
            (
                3,
                writer(&r)
                    .import(src.path(), state.path(), &options, |_| {})
                    .unwrap(),
            )
        } else {
            (2, retry.unwrap())
        };
        assert!(report.is_success(), "{case}: {report:?}");

        let referenced = final_refs(&r);
        let stored: BTreeSet<Hash> = r.blob_ids().into_iter().collect();
        let referenced_ids: BTreeSet<Hash> = referenced.values().map(|&(_, id)| id).collect();
        assert_eq!(referenced.len(), n, "{case}: every file referenced once");
        for (name, body) in &corpus {
            assert_eq!(referenced[*name].0, *blake3::hash(body).as_bytes());
        }
        let missing: Vec<_> = referenced_ids.difference(&stored).collect();
        assert!(missing.is_empty(), "{case}: referenced blob missing");
        let excess: BTreeSet<Hash> = stored.difference(&referenced_ids).copied().collect();
        let mut kept = 0;
        let mut replaced = Vec::new();
        for (name, &(digest, id)) in &staged_cut {
            let (fdigest, fid) = referenced[name];
            if replaced_sibling == Some(name.as_str()) {
                assert_ne!(
                    digest, fdigest,
                    "{case}/{name}: staged digest must not survive"
                );
                assert_ne!(id, fid, "{case}/{name}: staged ID must not survive");
            } else {
                assert_eq!(digest, fdigest, "{case}/{name}: staged digest");
            }
            if fid == id {
                kept += 1;
            } else {
                replaced.push(name.clone());
                eprintln!(
                    "{case}/{name}: digest={} staged={} final={} staged_stored={} staged_referenced={}",
                    hex(digest),
                    hex(id),
                    hex(fid),
                    stored.contains(&id),
                    referenced_ids.contains(&id)
                );
            }
        }
        let classified = excess
            .iter()
            .filter(|id| staged_cut.values().any(|(_, s)| s == *id))
            .count();
        let line = format!(
            "jobs={jobs} {case}: files={n} runs={runs} head_cut={head_cut} undo_marker={marker} outstanding={outstanding} puts_cut={puts_cut} stored_cut={} staged_cut={} staged_kept={kept} staged_replaced={} [{}..{}] head_final={} puts_total={} stored={} referenced={} excess={} excess_classified_as_cut_stage={classified}",
            stored_cut.len(),
            staged_cut.len(),
            replaced.len(),
            replaced.first().map_or("", String::as_str),
            replaced.last().map_or("", String::as_str),
            r.log_head().unwrap(),
            r.call_count(CallKind::PutBlob),
            stored.len(),
            referenced_ids.len(),
            excess.len(),
        );
        eprintln!("{line}");
        assert_eq!(referenced_ids.len(), n, "{case}: distinct file identities");
        assert_eq!(
            r.log_head().unwrap(),
            2,
            "{case}: exactly two committed records"
        );
        if control {
            assert_eq!(head_cut, 1);
            assert_eq!((marker, outstanding), (0, false));
            assert_eq!(excess.len(), 0);
            assert_eq!(replaced.len(), 1);
            assert!(!stored_cut.contains(&staged_cut[&replaced[0]].1));
        } else {
            assert_eq!((marker, outstanding), (2, true), "{case}");
            assert_eq!(head_cut, u64::from(case == "post-landed-reply-lost"));
            assert_eq!(
                (n, staged_cut.len(), stored_cut.len()),
                (FILES, staged_at_cut, staged_at_cut)
            );
            if let Some(name) = replaced_sibling {
                assert_eq!(replaced, [name]);
                assert_eq!(excess, BTreeSet::from([staged_cut[name].1]));
            } else {
                assert_eq!(
                    r.call_count(CallKind::PutBlob),
                    FILES,
                    "{case}: no duplicate PUTs"
                );
                summary.push((case, excess.len(), kept, replaced.len()));
            }
        }
    }
    let expected: Vec<_> = summary
        .iter()
        .map(|&(case, ..)| (case, 0, staged_at_cut, 0))
        .collect();
    assert_eq!(
        summary, expected,
        "(case, excess, staged IDs reused, staged IDs replaced)"
    );
}

#[test]
fn falling_head_after_an_ack_rolls_back_this_runs_memory_only() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("earlier", b"good")]);
    w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    put_files(src.path(), &[("new/photo", b"photo")]);
    let cut = std::sync::Once::new();
    let run = w.import(src.path(), state.path(), &opts(), |p| {
        if p.files_done == 2 {
            cut.call_once(|| r.fail_after(0, 1, RemoteError::HeadMismatch { head: 0 }));
        }
    });
    assert!(
        matches!(run, Err(Error::Remote(RemoteError::Protocol(_)))),
        "{run:?}"
    );
    let db = writer_db(state.path());
    let count = |table: &str| {
        db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!(
        (count("folders"), count("imported"), count("sources")),
        (0, 1, 1)
    );
    let retried = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!((retried.unchanged_files, retried.imported_files), (1, 1));
}

#[test]
fn undo_of_an_unanswered_post_does_not_duplicate_an_earlier_landed_batch() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let dir = tempdir().unwrap();
    for i in 0..1001 {
        fs::write(src.path().join(format!("photo{i}")), []).unwrap();
    }
    let cut = std::sync::Once::new();
    let result = w.import(src.path(), dir.path(), &opts(), |p| {
        if p.files_acked == 1000 {
            cut.call_once(|| r.fail_after(0, 1, RemoteError::Network("unknown file POST".into())));
        }
    });
    assert!(cut.is_completed() && result.is_err());
    assert_eq!(r.log_head().unwrap(), 1);
    let resumed = w.import(src.path(), dir.path(), &opts(), |_| {}).unwrap();
    assert_eq!(
        (
            resumed.unchanged_files,
            resumed.imported_files,
            r.log_head().unwrap()
        ),
        (1000, 1, 2)
    );
}

#[test]
fn uncertain_later_append_must_not_undo_a_negative_identity_witness() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let dir = tempdir().unwrap();
    let photo = src.path().join("a");
    fs::write(&photo, b"A").unwrap();
    let old_time = fs::metadata(&photo).unwrap().modified().unwrap();
    w.import(src.path(), dir.path(), &opts(), |_| {}).unwrap();
    // A second generation with a genuinely different size needs a new receipt.
    fs::write(&photo, b"BB").unwrap();
    for i in 0..1000 {
        fs::write(src.path().join(format!("z{i}")), []).unwrap();
    }
    let cut = std::sync::Once::new();
    let result = w.import(src.path(), dir.path(), &opts(), |p| {
        if p.files_acked == 1000 {
            cut.call_once(|| {
                // The POST landed but its final identity check will explicitly fail.
                fs::write(&photo, b"C").unwrap();
                fs::File::options()
                    .write(true)
                    .open(&photo)
                    .unwrap()
                    .set_modified(old_time)
                    .unwrap();
                r.fail_after(0, 1, RemoteError::Network("unknown second POST".into()));
            });
        }
    });
    assert!(cut.is_completed() && result.is_err());
    assert_eq!(r.log_head().unwrap(), 2);
    let db = writer_db(dir.path());
    assert!(
        db.query_row(
            "SELECT generation > 0 AND generation > coalesce((SELECT max(i.generation) FROM imported i WHERE i.src=s.id),-1) FROM sources s WHERE path=?",
            [photo.canonicalize().unwrap().as_os_str().as_encoded_bytes()],
            |r| r.get::<_, bool>(0)
        )
        .unwrap()
    );
    drop(db);
    let resumed = w.import(src.path(), dir.path(), &opts(), |_| {}).unwrap();
    let versions: Vec<_> = file_info(&r, "a")
        .iter()
        .map(|info| decrypt(&r, info))
        .collect();
    assert!(
        resumed.is_success() && versions.iter().any(|v| v == b"C"),
        "restart: {resumed:?}; all authenticated versions of a: {versions:?}"
    );
}

#[test]
fn swapping_album_back_does_not_escape_a_known_source_change_after_undo() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let (a, b) = (random_id().unwrap(), random_id().unwrap());
    append(&r, 1, vec![folder(a, ROOT_ID, "album")]);
    let options = super::ImportOptions {
        to: "/album".into(),
        ..opts()
    };
    let photo = src.path().join("photo");
    fs::write(&photo, b"A").unwrap();
    let old_time = photo.metadata().unwrap().modified().unwrap();
    assert!(
        w.import(src.path(), state.path(), &options, |_| {})
            .unwrap()
            .is_success()
    );
    append(
        &r,
        2,
        vec![folder(a, ROOT_ID, "other"), folder(b, ROOT_ID, "album")],
    );
    fs::write(&photo, b"BB").unwrap();
    let lose = std::sync::Once::new();
    assert!(
        w.import(src.path(), state.path(), &options, |p| {
            if p.files_done == 1 {
                lose.call_once(|| r.fail_after(0, 1, RemoteError::Network("lost POST".into())));
            }
        })
        .is_err()
    );
    let (id, bytes): (Id, Vec<u8>) = writer_db(state.path())
        .query_row("SELECT id,sealed FROM pending", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    r.append_log(&id, &bytes, Some(3)).unwrap();
    fs::write(&photo, b"C").unwrap();
    fs::File::options()
        .write(true)
        .open(&photo)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    append(
        &r,
        3,
        vec![folder(b, ROOT_ID, "other2"), folder(a, ROOT_ID, "album")],
    );
    // Replay now checks the BB witness against C. Its node at /album differs from
    // the one selected by this run, but the physical source and requested path do not.
    fs::write(src.path().join("z"), b"trigger retreat").unwrap();
    let retreat = std::sync::Once::new();
    let run = w.import(src.path(), state.path(), &options, |p| {
        if p.files_done == 2 {
            retreat.call_once(|| r.fail_after(0, 1, RemoteError::HeadMismatch { head: 0 }));
        }
    });
    assert!(retreat.is_completed() && matches!(run, Err(Error::Remote(RemoteError::Protocol(_)))));
    let resumed = w
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    let versions: Vec<_> = file_info(&r, "photo")
        .iter()
        .map(|f| decrypt(&r, f))
        .collect();
    assert!(
        resumed.is_success() && versions.iter().any(|v| v == b"C"),
        "restart: {resumed:?}; versions: {versions:?}"
    );
}

#[test]
fn confirming_a_changed_source_elsewhere_does_not_refresh_older_receipts() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let import = |to: &str| {
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: to.into(),
                ..opts()
            },
            |_| {},
        )
        .unwrap()
    };
    let photo = src.path().join("photo");
    fs::write(&photo, b"A").unwrap();
    let old = photo.metadata().unwrap().modified().unwrap();
    assert_eq!(import("/a").imported_files, 1);
    fs::write(&photo, b"BB").unwrap();
    assert_eq!(import("/b").imported_files, 1);
    fs::write(&photo, b"C").unwrap();
    fs::File::open(&photo).unwrap().set_modified(old).unwrap();
    assert_eq!(import("/a").imported_files, 1);
    assert!(
        file_info(&r, "photo")
            .iter()
            .any(|f| decrypt(&r, f) == b"C")
    );
}

#[test]
fn failed_unchanged_cohort_witness_survives_a_later_retreat() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let dir = src.path().join("trip");
    let b = dir.join("b");
    let away = tempdir().unwrap();
    let saved = away.path().join("saved");
    let replacement = away.path().join("replacement");
    fs::create_dir(&replacement).unwrap();
    let options = super::ImportOptions { jobs: 1, ..opts() };
    put_files(
        src.path(),
        &[("a", b"a"), ("aa", b"a"), ("ab", b"a"), ("trip/b", b"A")],
    );
    assert!(
        w.import(src.path(), state.path(), &options, |_| {})
            .unwrap()
            .is_success()
    );
    let mtime = b.metadata().unwrap().modified().unwrap();
    fs::write(&b, b"C").unwrap();
    fs::File::options()
        .write(true)
        .open(&b)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    fs::write(dir.join("z"), b"last cohort").unwrap();
    let hide = std::sync::Once::new();
    let restore = std::sync::Once::new();
    let retreat = std::sync::Once::new();
    let run = w.import(src.path(), state.path(), &options, |p| {
        if p.totals_known {
            hide.call_once(|| {
                fs::rename(&dir, &saved).unwrap();
                fs::rename(&replacement, &dir).unwrap();
            });
        }
        // The four-file all-unchanged preflight cannot have opened trip/b. Restore
        // its exact scanned inode (including ctime) after the first worker finishes.
        if p.files_done >= 1 {
            restore.call_once(|| {
                fs::rename(&dir, &replacement).unwrap();
                fs::rename(&saved, &dir).unwrap();
            });
        }
        if p.files_done == 5 {
            retreat.call_once(|| r.fail_after(0, 1, RemoteError::HeadMismatch { head: 0 }));
        }
    });
    assert!(restore.is_completed() && retreat.is_completed());
    assert!(
        matches!(run, Err(Error::Remote(RemoteError::Protocol(_)))),
        "{run:?}"
    );
    let resumed = w
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    let versions: Vec<_> = file_info(&r, "b")
        .iter()
        .map(|info| decrypt(&r, info))
        .collect();
    assert!(
        resumed.is_success() && versions.iter().any(|v| v == b"C"),
        "restart: {resumed:?}; versions: {versions:?}"
    );
}

#[test]
fn cohort_replans_every_unconfirmed_file_but_not_its_stable_sibling() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let away = tempdir().unwrap();
    let trip = src.path().join("trip");
    let saved = away.path().join("trip");
    let opts = super::ImportOptions { jobs: 1, ..opts() };
    put_files(
        src.path(),
        &[("a", b"A"), ("trip/b", b"A"), ("trip/c", b"A")],
    );
    assert_eq!(
        w.import(src.path(), state.path(), &opts, |_| {})
            .unwrap()
            .imported_files,
        3
    );
    for name in ["b", "c"] {
        let path = trip.join(name);
        let mtime = path.metadata().unwrap().modified().unwrap();
        fs::write(&path, b"C").unwrap();
        fs::File::open(path).unwrap().set_modified(mtime).unwrap();
    }
    let hide = std::sync::Once::new();
    let restore = std::sync::Once::new();
    let run = w
        .import(src.path(), state.path(), &opts, |p| {
            if p.totals_known {
                hide.call_once(|| fs::rename(&trip, &saved).unwrap());
            }
            if p.files_done >= 1 {
                restore.call_once(|| fs::rename(&saved, &trip).unwrap());
            }
        })
        .unwrap();
    assert!(run.is_success(), "{run:?}");
    assert_eq!((run.unchanged_files, run.imported_files), (1, 2));
    for name in ["b", "c"] {
        assert!(file_info(&r, name).iter().any(|f| decrypt(&r, f) == b"C"));
    }
}

#[test]
fn replanning_a_cohort_keeps_the_scanned_witness_for_its_other_branch() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let away = tempdir().unwrap();
    let trip = src.path().join("trip");
    let saved = away.path().join("trip");
    let b = src.path().join("b");
    let opts = super::ImportOptions { jobs: 1, ..opts() };
    put_files(src.path(), &[("a", b"A"), ("b", b"B"), ("trip/z", b"Z")]);
    assert_eq!(
        w.import(src.path(), state.path(), &opts, |_| {})
            .unwrap()
            .imported_files,
        3
    );
    let old = b.metadata().unwrap().modified().unwrap();
    let hide = std::sync::Once::new();
    let edit = std::sync::Once::new();
    let run = w
        .import(src.path(), state.path(), &opts, |p| {
            if p.totals_known {
                hide.call_once(|| fs::rename(&trip, &saved).unwrap());
            }
            if p.files_done == 1 {
                edit.call_once(|| {
                    fs::rename(&saved, &trip).unwrap();
                    fs::write(&b, b"C").unwrap();
                    fs::File::open(&b).unwrap().set_modified(old).unwrap();
                });
            }
        })
        .unwrap();
    assert!(edit.is_completed() && run.is_success(), "{run:?}");
    assert_eq!((run.unchanged_files, run.imported_files), (1, 2), "{run:?}");
    assert!(file_info(&r, "b").iter().any(|f| decrypt(&r, f) == b"C"));
}

#[test]
fn a_worker_prefix_failure_revokes_a_siblings_already_planned_skip() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let away = tempdir().unwrap();
    let trip = src.path().join("trip");
    let saved = away.path().join("trip");
    let opts = super::ImportOptions { jobs: 1, ..opts() };
    put_files(src.path(), &[("trip/a", b"A"), ("trip/b", b"B")]);
    assert_eq!(
        w.import(src.path(), state.path(), &opts, |_| {})
            .unwrap()
            .imported_files,
        2
    );
    let b = trip.join("b");
    let old = b.metadata().unwrap().modified().unwrap();
    fs::write(&b, b"C").unwrap();
    fs::File::open(b).unwrap().set_modified(old).unwrap();
    fs::write(trip.join("a"), b"longer").unwrap(); // mixed cohort, not the all-unchanged fast path
    let hide = std::sync::Once::new();
    let restore = std::sync::Once::new();
    let run = w
        .import(src.path(), state.path(), &opts, |p| {
            if p.totals_known {
                hide.call_once(|| fs::rename(&trip, &saved).unwrap());
            }
            if p.files_done == 1 {
                restore.call_once(|| fs::rename(&saved, &trip).unwrap());
            }
        })
        .unwrap();
    assert!(restore.is_completed());
    assert_eq!(run.failed.len(), 1, "{run:?}");
    assert_eq!((run.unchanged_files, run.imported_files), (0, 1), "{run:?}");
    assert!(file_info(&r, "b").iter().any(|f| decrypt(&r, f) == b"C"));
}

#[test]
fn a_worker_prefix_failure_rejects_an_older_prepared_upload() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let away = tempdir().unwrap();
    let trip = src.path().join("trip");
    let saved = away.path().join("trip");
    let opts = super::ImportOptions { jobs: 1, ..opts() };
    put_files(src.path(), &[("trip/a", b"A"), ("trip/b", b"B")]);
    let hide = std::sync::Once::new();
    let restore = std::sync::Once::new();
    let run = w
        .import(src.path(), state.path(), &opts, |p| {
            if p.files_done == 1 {
                hide.call_once(|| fs::rename(&trip, &saved).unwrap());
            }
            if p.files_done == 2 {
                restore.call_once(|| fs::rename(&saved, &trip).unwrap());
            }
        })
        .unwrap();
    assert!(restore.is_completed());
    assert_eq!(
        run.imported_files, 0,
        "a prepared under the fenced stage was posted: {run:?}"
    );
    assert!(file_info(&r, "a").is_empty());
    assert_eq!(
        w.import(src.path(), state.path(), &opts, |_| {})
            .unwrap()
            .imported_files,
        2
    );
}

#[test]
fn rejecting_a_replaced_source_folder_before_post_fences_its_files_after_undo() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let away = tempdir().unwrap();
    let album = src.path().join("album");
    let saved = away.path().join("saved");
    put_files(src.path(), &[("album/photo", b"A")]);
    assert_eq!(
        w.import(src.path(), state.path(), &opts(), |_| {})
            .unwrap()
            .imported_files,
        1
    );
    let mtime = album.join("photo").metadata().unwrap().modified().unwrap();
    fs::write(album.join("photo"), b"C").unwrap();
    fs::File::open(album.join("photo"))
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    fs::create_dir(src.path().join("unrelated")).unwrap();
    let options = super::ImportOptions {
        to: "/new".into(),
        ..opts()
    };
    let cut = std::sync::Once::new();
    let result = w.import(src.path(), state.path(), &options, |p| {
        if p.totals_known {
            cut.call_once(|| {
                fs::rename(&album, &saved).unwrap();
                // Replay succeeds; the rebuilt folder batch's actual POST retreats.
                r.fail_after(1, 1, RemoteError::HeadMismatch { head: 0 });
            });
        }
    });
    assert!(cut.is_completed() && matches!(result, Err(Error::Remote(RemoteError::Protocol(_)))));
    fs::rename(saved, album).unwrap();
    let again = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!(again.imported_files, 1, "{again:?}");
    assert!(
        file_info(&r, "photo")
            .iter()
            .any(|f| decrypt(&r, f) == b"C")
    );
}

#[test]
fn a_failed_pending_ancestor_check_fences_its_other_remembered_children() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let away = tempdir().unwrap();
    let other = tempdir().unwrap();
    put_files(src.path(), &[("trip/a", b"A"), ("trip/b", b"B")]);
    let run = || w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!(run().imported_files, 2);
    let trip = src.path().join("trip");
    let b = trip.join("b");
    let time = b.metadata().unwrap().modified().unwrap();
    fs::write(&b, b"C").unwrap();
    fs::File::open(b).unwrap().set_modified(time).unwrap();
    fs::write(trip.join("a"), b"new A").unwrap();
    let cut = std::sync::Once::new();
    let pending = w.import(src.path(), state.path(), &opts(), |p| {
        if p.files_done == 2 {
            cut.call_once(|| r.fail_after(0, 1, RemoteError::Network("cut".into())));
        }
    });
    assert!(cut.is_completed() && pending.is_err());
    let (id, bytes): (Id, Vec<u8>) = writer_db(state.path())
        .query_row("SELECT id,sealed FROM pending", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    r.append_log(&id, &bytes, None).unwrap();
    let saved = away.path().join("saved");
    fs::rename(&trip, &saved).unwrap();
    fs::write(&trip, b"not a directory").unwrap();
    // Reconciliation walks the saved trip component (ENOTDIR), even though
    // this invocation scans another source. Then its unrelated POST retreats.
    fs::create_dir(other.path().join("new")).unwrap();
    r.fail_after(2, 1, RemoteError::HeadMismatch { head: 0 });
    let result = w.import(other.path(), state.path(), &opts(), |_| {});
    assert!(
        matches!(result, Err(Error::Remote(RemoteError::Protocol(_)))),
        "{result:?}"
    );
    fs::remove_file(&trip).unwrap();
    fs::rename(saved, trip).unwrap();
    let again = run();
    let versions: Vec<_> = file_info(&r, "b").iter().map(|f| decrypt(&r, f)).collect();
    assert!(
        versions.iter().any(|v| v == b"C"),
        "{again:?}: {versions:?}"
    );
}

#[test]
fn a_folder_post_retreat_does_not_forget_a_different_size_already_seen_in_the_scan() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let photo = src.path().join("photo");
    put_files(src.path(), &[("photo", b"A")]);
    let mtime = photo.metadata().unwrap().modified().unwrap();
    let run = || w.import(src.path(), state.path(), &opts(), |_| {});
    assert_eq!(run().unwrap().imported_files, 1);
    fs::write(&photo, b"BB").unwrap();
    fs::create_dir(src.path().join("new")).unwrap();
    // Only the folder POST: no file stage has been selected yet.
    r.fail_after(1, 1, RemoteError::HeadMismatch { head: 0 });
    assert!(matches!(
        run(),
        Err(Error::Remote(RemoteError::Protocol(_)))
    ));
    fs::write(&photo, b"C").unwrap();
    fs::File::open(photo).unwrap().set_modified(mtime).unwrap();
    let resumed = run().unwrap();
    assert_eq!(resumed.imported_files, 1, "{resumed:?}");
    assert!(
        file_info(&r, "photo")
            .iter()
            .any(|f| decrypt(&r, f) == b"C")
    );
}

#[test]
fn scan_type_replacements_fence_the_file_itself_or_its_old_children() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let away = tempdir().unwrap();
    let run = || w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    put_files(src.path(), &[("album/photo", b"A"), ("note", b"A")]);
    assert_eq!(run().imported_files, 2);
    for name in ["album/photo", "note"] {
        let file = src.path().join(name);
        let time = file.metadata().unwrap().modified().unwrap();
        fs::write(&file, b"C").unwrap();
        fs::File::open(file).unwrap().set_modified(time).unwrap();
    }
    for name in ["album", "note"] {
        fs::rename(src.path().join(name), away.path().join(name)).unwrap();
    }
    fs::create_dir(src.path().join("note")).unwrap();
    fs::write(src.path().join("album"), b"file not dir").unwrap();
    assert!(run().is_success());
    fs::remove_dir(src.path().join("note")).unwrap();
    fs::remove_file(src.path().join("album")).unwrap();
    for name in ["album", "note"] {
        fs::rename(away.path().join(name), src.path().join(name)).unwrap();
    }
    let again = run();
    assert_eq!(again.imported_files, 2, "{again:?}");
}

#[test]
fn a_canonical_import_root_below_a_former_file_disproves_that_file_too() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let photo = src.path().join("photo");
    put_files(src.path(), &[("photo", b"A")]);
    let mtime = photo.metadata().unwrap().modified().unwrap();
    let run = |path: &Path| w.import(path, state.path(), &opts(), |_| {}).unwrap();
    assert_eq!(run(src.path()).imported_files, 1);
    fs::remove_file(&photo).unwrap();
    fs::create_dir_all(photo.join("sub")).unwrap();
    assert!(run(&photo.join("sub")).is_success());
    fs::remove_dir_all(&photo).unwrap();
    fs::write(&photo, b"C").unwrap();
    fs::File::open(&photo).unwrap().set_modified(mtime).unwrap();
    assert_eq!(run(src.path()).imported_files, 1);
}

#[test]
fn scanning_a_former_file_as_the_import_root_fences_its_older_receipt() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let photo = src.path().join("photo");
    put_files(src.path(), &[("photo", b"A")]);
    let mtime = photo.metadata().unwrap().modified().unwrap();
    let run = || w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!(run().imported_files, 1);
    fs::remove_file(&photo).unwrap();
    fs::create_dir(&photo).unwrap();
    fs::create_dir(photo.join("sub")).unwrap();
    // The replay succeeds but the conditional append of sub sees a retreat.
    r.fail_after(1, 1, RemoteError::HeadMismatch { head: 0 });
    assert!(matches!(
        w.import(&photo, state.path(), &opts(), |_| {}),
        Err(Error::Remote(RemoteError::Protocol(_)))
    ));
    fs::remove_dir_all(&photo).unwrap();
    fs::write(&photo, b"C").unwrap();
    fs::File::open(photo).unwrap().set_modified(mtime).unwrap();
    let again = run();
    let versions: Vec<_> = file_info(&r, "photo")
        .iter()
        .map(|f| decrypt(&r, f))
        .collect();
    assert!(
        versions.iter().any(|v| v == b"C"),
        "{again:?}: {versions:?}"
    );
}

#[test]
fn a_scan_that_encounters_a_symlink_fences_confirmations_below_it() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let away = tempdir().unwrap();
    let album = src.path().join("album");
    put_files(src.path(), &[("album/p", b"A"), ("album2/p", b"B")]);
    let run = || w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!(run().imported_files, 2);
    let photo = album.join("p");
    let mtime = photo.metadata().unwrap().modified().unwrap();
    fs::write(&photo, b"C").unwrap();
    fs::File::open(&photo).unwrap().set_modified(mtime).unwrap();
    let saved = away.path().join("saved");
    fs::rename(&album, &saved).unwrap();
    symlink(&saved, &album).unwrap();
    assert_eq!(run().skipped.len(), 1);
    fs::remove_file(&album).unwrap();
    fs::rename(saved, album).unwrap();
    let again = run();
    assert_eq!((again.unchanged_files, again.imported_files), (1, 1));
    assert!(file_info(&r, "p").iter().any(|f| decrypt(&r, f) == b"C"));
}

#[test]
fn undo_does_not_rehabilitate_a_diagnosed_pending_record() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let other = tempdir().unwrap();
    let dir = tempdir().unwrap();
    put_files(src.path(), &[("bad", b"photo")]);
    interrupt_before_post(&r, src.path(), dir.path());
    let (id, sealed): (Id, Vec<u8>) = writer_db(dir.path())
        .query_row("SELECT id,sealed FROM pending", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    let seq = r.append_log(&id, &sealed, Some(0)).unwrap();
    r.store_log_payload_unchecked(seq, b"unreadable".to_vec())
        .unwrap();
    put_files(other.path(), &[("healthy", b"ok")]);
    let cut = std::sync::Once::new();
    let run = w.import(other.path(), dir.path(), &opts(), |p| {
        if p.files_done == 1 {
            cut.call_once(|| r.fail_after(0, 1, RemoteError::HeadMismatch { head: 0 }));
        }
    });
    assert!(cut.is_completed() && matches!(run, Err(Error::Remote(RemoteError::Protocol(_)))));
    r.store_log_payload_unchecked(seq, sealed).unwrap();
    let again = w.import(other.path(), dir.path(), &opts(), |_| {}).unwrap();
    assert!(
        again
            .failed
            .iter()
            .any(|issue| issue.path.ends_with("bad") && issue.reason.contains("seq 1")),
        "undo cleared a persisted diagnosis without --repair: {again:?}"
    );
}

#[test]
fn known_retreat_undo_keeps_the_change_behind_an_undone_confirmation() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let dir = tempdir().unwrap();
    let photo = src.path().join("a");
    fs::write(&photo, b"A").unwrap();
    let old_time = photo.metadata().unwrap().modified().unwrap();
    w.import(src.path(), dir.path(), &opts(), |_| {}).unwrap();
    fs::write(&photo, b"BB").unwrap();
    for i in 0..1000 {
        fs::write(src.path().join(format!("z{i}")), []).unwrap();
    }
    let cut = std::sync::Once::new();
    let result = w.import(src.path(), dir.path(), &opts(), |p| {
        if p.files_acked == 1000 {
            cut.call_once(|| r.fail_after(0, 1, RemoteError::HeadMismatch { head: 0 }));
        }
    });
    assert!(cut.is_completed() && matches!(result, Err(Error::Remote(RemoteError::Protocol(_)))));
    fs::write(&photo, b"C").unwrap();
    fs::File::open(&photo)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    let resumed = w.import(src.path(), dir.path(), &opts(), |_| {}).unwrap();
    assert!(resumed.is_success());
    assert!(
        file_info(&r, "a").iter().any(|f| decrypt(&r, f) == b"C"),
        "{resumed:?}"
    );
}

#[test]
fn failed_skip_witness_invalidates_an_older_receipt_even_without_a_post() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let dir = tempdir().unwrap();
    let photo = src.path().join("photo");
    fs::write(&photo, b"A").unwrap();
    let old_time = photo.metadata().unwrap().modified().unwrap();
    w.import(src.path(), dir.path(), &opts(), |_| {}).unwrap();
    let cut = std::sync::Once::new();
    let run = w
        .import(src.path(), dir.path(), &opts(), |p| {
            if p.files_done == 1 {
                cut.call_once(|| {
                    fs::write(&photo, b"C").unwrap();
                    fs::File::open(&photo)
                        .unwrap()
                        .set_modified(old_time)
                        .unwrap();
                });
            }
        })
        .unwrap();
    assert!(cut.is_completed() && !run.is_success());
    let resumed = w.import(src.path(), dir.path(), &opts(), |_| {}).unwrap();
    assert_eq!(resumed.imported_files, 1, "{resumed:?}");
    assert!(
        file_info(&r, "photo")
            .iter()
            .any(|f| decrypt(&r, f) == b"C")
    );
}

#[test]
fn a_late_post_wins_the_cas_and_is_reconciled_on_the_following_run() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("photo", b"original")]);
    interrupt_before_post(&r, src.path(), state.path());
    let (id, sealed): (Id, Vec<u8>) = writer_db(state.path())
        .query_row("SELECT id,sealed FROM pending", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    let delivered = std::sync::Once::new();
    let race = writer(&r).import(src.path(), state.path(), &opts(), |p| {
        if p.files_done == 1 {
            delivered.call_once(|| {
                assert_eq!(r.append_log(&id, &sealed, Some(0)).unwrap(), 1);
            });
        }
    });
    assert!(matches!(
        race,
        Err(Error::Remote(RemoteError::HeadMismatch { .. }))
    ));
    let report = writer(&r)
        .import(src.path(), state.path(), &opts(), |_| {})
        .unwrap();
    assert_eq!((report.unchanged_files, r.log_head().unwrap()), (1, 1));
}

#[test]
fn unaccepted_intent_after_server_restore_never_commits_a_missing_blob() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("photo", b"original")]);
    interrupt_before_post(&r, src.path(), state.path());
    // Server was restored to just before the PUT. Same genuine header and log head.
    let ids = r.blob_ids();
    assert_eq!(ids.len(), 1);
    r.remove_blob(&ids[0]);
    let resumed = writer(&r).import(src.path(), state.path(), &opts(), |_| {});
    for file in file_info(&r, "photo") {
        let chunk = file.chunk_id(0).unwrap();
        assert!(
            r.has_blob(&chunk).unwrap(),
            "published missing chunk: {resumed:?}"
        );
        assert_eq!(decrypt(&r, &file), b"original");
    }
    if resumed.is_ok_and(|report| report.is_success()) {
        assert_eq!(file_info(&r, "photo").len(), 1);
    }
}

#[test]
fn first_promotion_of_accepted_pending_photo_must_not_certify_a_missing_chunk() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("photo", b"only remaining original")]);
    interrupt_before_post(&r, src.path(), state.path());
    let db = writer_db(state.path());
    let (id, sealed): (Id, Vec<u8>) = db
        .query_row("SELECT id,sealed FROM pending", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    r.append_log(&id, &sealed, Some(0)).unwrap();
    let blob = file_info(&r, "photo")[0].chunk_id(0).unwrap();
    r.remove_blob(&blob);
    let report = writer(&r)
        .import(src.path(), state.path(), &opts(), |_| {})
        .unwrap();
    let available = file_info(&r, "photo")
        .iter()
        .any(|f| r.has_blob(&f.chunk_id(0).unwrap()).unwrap());
    assert!(
        available || !report.is_success(),
        "no restorable version after first successful confirmation: {report:?}"
    );
}

#[test]
fn repair_can_retire_an_accepted_but_now_damaged_pending_record() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("photo", b"original")]);
    interrupt_before_post(&r, src.path(), state.path());
    // Model server acceptance then process death before SQLite's ack transaction.
    let db = writer_db(state.path());
    let (id, sealed): (Id, Vec<u8>) = db
        .query_row("SELECT id,sealed FROM pending", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(r.append_log(&id, &sealed, Some(0)).unwrap(), 1);
    r.store_log_payload_unchecked(1, b"damaged".to_vec())
        .unwrap();
    let repair = super::ImportOptions {
        repair: true,
        ..opts()
    };
    let run = || writer(&r).import(src.path(), state.path(), &repair, |_| {});
    let first = run();
    let again = run();
    let pending: i64 = db
        .query_row("SELECT count(*) FROM pending", [], |row| row.get(0))
        .unwrap();
    assert!(
        again.is_ok_and(|report| report.is_success() && report.unchanged_files == 1),
        "repair never finishes: first={first:?}, pending={pending}, head={}",
        r.log_head().unwrap()
    );
    assert_eq!(r.log_head().unwrap(), 2);
    assert_eq!(pending, 0);
}

#[test]
fn damaged_pending_file_reports_seq_even_when_resuming_another_tree() {
    let r = server();
    let src = tempdir().unwrap();
    let other = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("lost", b"original")]);
    interrupt_before_post(&r, src.path(), state.path());
    let db = writer_db(state.path());
    let (id, sealed): (Id, Vec<u8>) = db
        .query_row("SELECT id,sealed FROM pending", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    r.append_log(&id, &sealed, Some(0)).unwrap();
    r.store_log_payload_unchecked(1, b"damaged".to_vec())
        .unwrap();
    put_files(other.path(), &[("healthy", b"ok")]);
    let run = |p: &Path| writer(&r).import(p, state.path(), &opts(), |_| {}).unwrap();
    let report = run(other.path());
    assert_eq!(report.imported_files, 1);
    assert!(
        report
            .failed
            .iter()
            .any(|p| p.path.ends_with("lost") && p.reason.contains("seq 1")),
        "{report:?}"
    );
    // A later successful upload is not a repair of the missing photo.
    assert!(
        run(other.path())
            .failed
            .iter()
            .any(|p| p.path.ends_with("lost") && p.reason.contains("seq 1"))
    );
    assert!(!run(src.path()).is_success());
}

#[test]
fn unresolved_records_for_one_path_at_two_destinations_report_both_sequences() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let other = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("p", b"photo")]);
    let mut sequences = Vec::new();
    for to in ["/a", "/b"] {
        let cut = std::sync::Once::new();
        let res = w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: to.into(),
                ..opts()
            },
            |p| {
                if p.files_done == 1 {
                    cut.call_once(|| r.fail_after(0, 1, RemoteError::Network("cut".into())));
                }
            },
        );
        assert!(res.is_err());
        let (id, bytes): (Id, Vec<u8>) = writer_db(state.path())
            .query_row("SELECT id,sealed FROM pending", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        let seq = r.append_log(&id, &bytes, None).unwrap();
        r.store_log_payload_unchecked(seq, b"bad".to_vec()).unwrap();
        sequences.push(seq);
    }
    let report = w
        .import(other.path(), state.path(), &opts(), |_| {})
        .unwrap();
    for seq in sequences {
        assert!(
            report
                .failed
                .iter()
                .any(|p| p.path.ends_with("p") && p.reason.contains(&format!("seq {seq}:"))),
            "{report:?}"
        );
    }
}

#[test]
fn repair_reports_an_unrecoverable_pending_file_that_is_no_longer_in_the_scan() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("photo", b"original")]);
    interrupt_before_post(&r, src.path(), state.path());
    let db = writer_db(state.path());
    let (id, sealed): (Id, Vec<u8>) = db
        .query_row("SELECT id,sealed FROM pending", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    let seq = r.append_log(&id, &sealed, Some(0)).unwrap();
    r.store_log_payload_unchecked(seq, b"damaged".to_vec())
        .unwrap();
    fs::remove_file(src.path().join("photo")).unwrap();
    put_files(src.path(), &[("later", b"healthy")]);
    let result = writer(&r)
        .import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                repair: true,
                ..opts()
            },
            |_| {},
        )
        .unwrap();
    assert_eq!(result.imported_files, 1);
    assert!(
        result
            .failed
            .iter()
            .any(|i| i.path.ends_with("photo") && i.reason.contains("seq 1")),
        "explicit repair neither recovered nor reported the only photo: {result:?}"
    );
}

#[test]
fn accepted_pending_file_receipt_survives_intervening_writer() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("pic", b"pic")]);
    let w = writer(&r);
    // Once preparation completes the next transport boundary is the append.
    let armed = std::sync::atomic::AtomicBool::new(false);
    assert!(
        w.import(src.path(), state.path(), &opts(), |p| {
            if p.files_done == 1 && !armed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                r.fail_after(0, 1, RemoteError::Network("disconnected".into()));
            }
        })
        .is_err()
    );
    let db = writer_db(state.path());
    let (id, sealed, head): (Id, Vec<u8>, [u8; 8]) = db
        .query_row("SELECT id,sealed,head FROM pending", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    let count = |sql| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(count("SELECT count(*) FROM receipts"), 1);
    assert_eq!(count("SELECT count(*) FROM imported"), 0);
    // This is exactly the state after the server commits but the reply is lost.
    assert_eq!(
        r.append_log(&id, &sealed, Some(u64::from_be_bytes(head)))
            .unwrap(),
        1
    );
    assert_eq!(
        append(
            &r,
            1,
            vec![folder(random_id().unwrap(), ROOT_ID, "elsewhere")]
        ),
        2
    );
    let report = writer(&r)
        .import(src.path(), state.path(), &opts(), |_| {})
        .unwrap();
    assert!(report.is_success());
    assert_eq!((report.imported_files, report.unchanged_files), (0, 1));
    assert_eq!(r.log_head().unwrap(), 2);
    assert_eq!(count("SELECT count(*) FROM imported"), 1);
    assert_eq!(count("SELECT count(*) FROM pending"), 0);
    assert_eq!(count("SELECT count(*) FROM staging"), 0);
    assert_eq!(decrypt(&r, &file_info(&r, "pic")[0]), b"pic");
}

#[test]
fn pending_alias_receipt_rechecks_the_physical_path_too() {
    let r = server();
    let lab = tempdir().unwrap();
    let state = tempdir().unwrap();
    let disk = lab.path().join("disk");
    let alias = lab.path().join("current");
    let retired = lab.path().join("retired");
    put_files(&disk, &[("photos/p", b"old")]);
    let mtime = disk
        .join("photos/p")
        .metadata()
        .unwrap()
        .modified()
        .unwrap();
    symlink(&disk, &alias).unwrap();
    interrupt_before_post(&r, &alias.join("photos"), state.path());
    fs::rename(&disk, &retired).unwrap();
    put_files(&disk, &[("photos/p", b"new")]);
    fs::File::open(disk.join("photos/p"))
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    fs::remove_file(&alias).unwrap();
    symlink(&retired, &alias).unwrap();
    let result = writer(&r)
        .import(&disk.join("photos"), state.path(), &opts(), |_| {})
        .unwrap();
    assert_eq!(result.imported_files, 1);
    let stored = file_info(&r, "p");
    assert_eq!(stored.len(), 1);
    assert_eq!(decrypt(&r, &stored[0]), b"new");
}

#[test]
fn unaccepted_pending_file_is_revalidated_after_a_timestamp_preserving_edit() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let w = writer(&r);
    let path = src.path().join("photo");
    put_files(src.path(), &[("photo", b"one")]);
    let mtime = path.metadata().unwrap().modified().unwrap();
    let cut = std::sync::atomic::AtomicBool::new(false);
    assert!(
        w.import(src.path(), state.path(), &opts(), |p| {
            if p.files_done == 1 && !cut.swap(true, std::sync::atomic::Ordering::SeqCst) {
                r.fail_after(0, 1, RemoteError::Network("append not received".into()));
            }
        })
        .is_err()
    );
    assert_eq!(r.log_head().unwrap(), 0);
    // Atomic save guarantees different inode; the new file has the old mtime and size.
    let next = src.path().join("next");
    fs::write(&next, b"two").unwrap();
    fs::File::open(&next).unwrap().set_modified(mtime).unwrap();
    fs::rename(next, path).unwrap();
    let resumed = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert!(resumed.is_success());
    let versions: Vec<_> = file_info(&r, "photo")
        .iter()
        .map(|f| decrypt(&r, f))
        .collect();
    assert!(
        versions.iter().any(|v| v == b"two"),
        "resume={resumed:?}, stored={versions:?}"
    );
}

#[test]
fn only_pending_receipts_use_inode_and_ctime_on_resume() {
    for accepted in [true, false] {
        let r = server();
        let src = tempdir().unwrap();
        let state = tempdir().unwrap();
        let w = writer(&r);
        put_files(src.path(), &[("photo", b"one"), ("sibling", b"ok")]);
        let path = src.path().join("photo");
        let mtime = path.metadata().unwrap().modified().unwrap();
        let cut = std::sync::atomic::AtomicBool::new(false);
        assert!(
            w.import(src.path(), state.path(), &opts(), |p| {
                if p.files_done == 2 && !cut.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    r.fail_after(0, 1, RemoteError::Network("no ack".into()));
                }
            })
            .is_err()
        );
        if accepted {
            let db = writer_db(state.path());
            let (id, sealed): (Id, Vec<u8>) = db
                .query_row("SELECT id,sealed FROM pending", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            r.append_log(&id, &sealed, Some(0)).unwrap();
        }
        let replace = |bytes: &[u8]| {
            let next = src.path().join("next");
            fs::write(&next, bytes).unwrap();
            fs::File::open(&next).unwrap().set_modified(mtime).unwrap();
            fs::rename(next, &path).unwrap();
        };
        replace(b"two");
        let run = || w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
        assert!(run().is_success());
        let versions: Vec<_> = file_info(&r, "photo")
            .iter()
            .map(|f| decrypt(&r, f))
            .collect();
        let expected = if accepted {
            vec![b"one", b"two"]
        } else {
            vec![b"two"]
        };
        assert_eq!(versions, expected);
        assert_eq!(file_info(&r, "sibling").len(), 1);
        replace(b"tri");
        let head = r.log_head().unwrap();
        assert_eq!(run().unchanged_files, 2);
        assert_eq!(r.log_head().unwrap(), head);
    }
}

#[test]
fn pending_source_directory_replaced_by_a_file_is_not_created_on_resume() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::create_dir(src.path().join("entry")).unwrap();
    // read_log succeeds, directory POST never reaches the server.
    r.fail_after(1, 1, RemoteError::Network("lost request".into()));
    assert!(w.import(src.path(), state.path(), &opts(), |_| {}).is_err());
    assert_eq!(r.log_head().unwrap(), 0);
    fs::remove_dir(src.path().join("entry")).unwrap();
    put_files(src.path(), &[("entry", b"now a photo")]);
    let result = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    let all = records(&r);
    let kinds: Vec<_> = all
        .iter()
        .flat_map(|(_, record)| &record.ops)
        .filter_map(|op| match &op.kind {
            Some(op::Kind::Put(p)) if p.name == "entry" => Some(p.kind),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        [NodeKind::File as i32],
        "unaccepted folder resurrected: {result:?}"
    );
}

#[test]
fn occupied_id_with_different_authentic_bytes_is_not_a_folder_receipt() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("album/photo", b"original")]);
    let run = || w.import(src.path(), state.path(), &opts(), |_| {});
    r.fail_after(1, 1, RemoteError::Network("before folder post".into()));
    assert!(run().is_err());
    let id: Id = writer_db(state.path())
        .query_row("SELECT id FROM pending", [], |row| row.get(0))
        .unwrap();
    let fx = fixture();
    let k = fx
        .header
        .open_with_recovery_key(&fx.recovery)
        .unwrap()
        .log_key();
    let other = LogRecord {
        device_id: vec![51; 16],
        device_counter: 1,
        ops: vec![folder(random_id().unwrap(), ROOT_ID, "different")],
        ..Default::default()
    };
    let bytes = seal_record(&k, fx.header.vault_id(), &id, &other).unwrap();
    r.append_log(&id, &bytes, Some(0)).unwrap();
    let report = run().unwrap();
    let head = r.log_head().unwrap();
    assert!(
        head == 1 && r.blob_ids().is_empty(),
        "an occupied id with different operations proves no route; head={head} {report:?}"
    );
    let db = writer_db(state.path());
    for table in ["folders", "routes", "pending_folders", "pending"] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0,
            "{table}"
        );
    }
    for path in ["album", "album/photo"] {
        assert!(
            report
                .failed
                .iter()
                .any(|i| i.path == Path::new(path) && i.reason.contains("seq 1"))
        );
    }
    let repair = w
        .import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                repair: true,
                ..opts()
            },
            |_| {},
        )
        .unwrap();
    assert!(repair.is_success());
    assert_eq!((repair.created_directories, repair.imported_files), (1, 1));
    assert_eq!(run().unwrap().unchanged_files, 1);
}

#[test]
fn repairing_a_folder_and_its_damaged_pending_file_discharges_the_path() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::create_dir(src.path().join("album")).unwrap();
    let w = writer(&r);
    w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    put_files(src.path(), &[("album/p", b"photo")]);
    let cut = std::sync::Once::new();
    assert!(
        w.import(src.path(), state.path(), &opts(), |p| {
            if p.files_done == 1 {
                cut.call_once(|| r.fail_after(0, 1, RemoteError::Network("before append".into())));
            }
        })
        .is_err()
    );
    let (id, bytes): (Id, Vec<u8>) = writer_db(state.path())
        .query_row("SELECT id,sealed FROM pending", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(r.append_log(&id, &bytes, None).unwrap(), 2);
    for seq in [1, 2] {
        r.store_log_payload_unchecked(seq, b"damaged".to_vec())
            .unwrap();
    }
    let run = |repair| {
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions { repair, ..opts() },
            |_| {},
        )
        .unwrap()
    };
    let fixed = run(true);
    assert_eq!(fixed.imported_files, 1);
    assert!(fixed.is_success(), "repaired path still blocked: {fixed:?}");
    assert_eq!(run(false).unchanged_files, 1);
}

#[test]
fn recreating_a_removed_destination_can_finish_its_damaged_pending_file_repair() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let w = writer(&r);
    let options = |repair| super::ImportOptions {
        to: "/album".into(),
        repair,
        ..opts()
    };
    w.import(src.path(), state.path(), &options(false), |_| {})
        .unwrap();
    let first = records(&r);
    let Some(op::Kind::Put(dir)) = &first[0].1.ops[0].kind else {
        panic!("expected directory")
    };
    let old = dir.id.as_slice().try_into().unwrap();
    put_files(src.path(), &[("photo", b"my original")]);
    let cut = std::sync::Once::new();
    assert!(
        w.import(src.path(), state.path(), &options(false), |p| {
            if p.files_done == 1 {
                cut.call_once(|| r.fail_after(0, 1, RemoteError::Network("before reply".into())));
            }
        })
        .is_err()
    );
    let (id, sealed): (Id, Vec<u8>) = writer_db(state.path())
        .query_row("SELECT id,sealed FROM pending", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(r.append_log(&id, &sealed, Some(1)).unwrap(), 2);
    r.store_log_payload_unchecked(2, b"damaged".to_vec())
        .unwrap();
    append(&r, 1, vec![Op::remove(old, 1)]);
    let run = |repair| {
        w.import(src.path(), state.path(), &options(repair), |_| {})
            .unwrap()
    };
    let repaired = run(true);
    assert_eq!(
        (repaired.created_directories, repaired.imported_files),
        (1, 1)
    );
    let again = run(true);
    assert!(
        repaired.is_success() && again.is_success(),
        "repair: {repaired:?}; next repair: {again:?}"
    );
}

#[test]
fn repairing_into_a_peer_recreated_album_discharges_the_file_diagnosis() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let album = random_id().unwrap();
    append(&r, 1, vec![folder(album, ROOT_ID, "album")]);
    put_files(src.path(), &[("photo", b"my original")]);
    let import = |repair, lose_post| {
        let cut = std::sync::Once::new();
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: "/album".into(),
                repair,
                ..opts()
            },
            |p| {
                if lose_post && p.files_done == 1 {
                    cut.call_once(|| {
                        r.fail_after(0, 1, RemoteError::Network("before POST".into()))
                    });
                }
            },
        )
    };
    assert!(import(false, true).is_err());
    let (id, bytes): (Id, Vec<u8>) = writer_db(state.path())
        .query_row("SELECT id,sealed FROM pending", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    let seq = r.append_log(&id, &bytes, Some(1)).unwrap();
    r.store_log_payload_unchecked(seq, b"damaged".to_vec())
        .unwrap();
    append(
        &r,
        2,
        vec![
            Op::remove(album, 1),
            folder(random_id().unwrap(), ROOT_ID, "album"),
        ],
    );
    let repair = import(true, false).unwrap();
    let again = import(false, false).unwrap();
    assert_eq!(repair.imported_files, 1);
    assert_eq!(again.unchanged_files, 1);
    assert!(
        repair.is_success() && again.is_success(),
        "repair: {repair:?}; again: {again:?}"
    );
}

fn damage_only_pending(r: &MemoryRemote, state: &Path) -> u64 {
    let (id, bytes): (Id, Vec<u8>) = writer_db(state)
        .query_row("SELECT id,sealed FROM pending", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    let seq = r.append_log(&id, &bytes, None).unwrap();
    r.store_log_payload_unchecked(seq, b"damaged".to_vec())
        .unwrap();
    seq
}

#[test]
fn a_damaged_repair_does_not_retire_the_original_diagnosis() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let other = tempdir().unwrap();
    put_files(src.path(), &[("photo", b"photo")]);
    interrupt_before_post(&r, src.path(), state.path());
    let first = damage_only_pending(&r, state.path());
    let diagnose = || {
        w.import(other.path(), state.path(), &opts(), |_| {})
            .unwrap()
    };
    assert!(
        diagnose()
            .failed
            .iter()
            .any(|i| i.reason.contains(&format!("seq {first}:")))
    );
    let cut = std::sync::Once::new();
    let repair = w.import(
        src.path(),
        state.path(),
        &super::ImportOptions {
            repair: true,
            ..opts()
        },
        |p| {
            if p.files_done == 1 {
                cut.call_once(|| r.fail_after(0, 1, RemoteError::Network("cut".into())));
            }
        },
    );
    assert!(cut.is_completed() && repair.is_err());
    let second = damage_only_pending(&r, state.path());
    let report = diagnose();
    for seq in [first, second] {
        assert!(
            report
                .failed
                .iter()
                .any(|i| i.path.ends_with("photo") && i.reason.contains(&format!("seq {seq}:"))),
            "lost diagnosis at seq {seq}: {report:?}"
        );
    }

    let repaired = w
        .import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                repair: true,
                ..opts()
            },
            |_| {},
        )
        .unwrap();
    assert!(repaired.is_success(), "{repaired:?}");
    assert_eq!(repaired.imported_files, 1);
    assert!(diagnose().is_success(), "confirmed repair left a diagnosis");

    let repeat = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert!(repeat.is_success(), "{repeat:?}");
    assert_eq!(repeat.imported_files, 0);
    assert_eq!(repeat.unchanged_files, 1);
    assert_eq!(r.log_head().unwrap(), second + 1);
}

#[test]
fn a_damaged_folder_repair_keeps_both_sequences_until_confirmation() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let other = tempdir().unwrap();
    fs::create_dir(src.path().join("trip")).unwrap();
    let run = |path, repair| {
        w.import(
            path,
            state.path(),
            &super::ImportOptions { repair, ..opts() },
            |_| {},
        )
    };
    let mut sequences = Vec::new();
    for repair in [false, true] {
        r.fail_after(1, 1, RemoteError::Network("cut before folder POST".into()));
        assert!(run(src.path(), repair).is_err());
        sequences.push(damage_only_pending(&r, state.path()));
        let diagnosed = run(other.path(), false).unwrap();
        for seq in &sequences {
            assert!(
                diagnosed
                    .failed
                    .iter()
                    .any(|p| p.path.ends_with("trip") && p.reason.contains(&format!("seq {seq}:"))),
                "{diagnosed:?}"
            );
        }
    }
    let fixed = run(src.path(), true).unwrap();
    assert!(
        fixed.is_success() && fixed.created_directories == 1,
        "{fixed:?}"
    );
    assert!(run(other.path(), false).unwrap().is_success());
}

#[test]
fn repairing_at_a_renamed_node_does_not_discharge_the_original_route() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let album = random_id().unwrap();
    append(&r, 1, vec![folder(album, ROOT_ID, "album")]);
    put_files(src.path(), &[("photo", b"photo")]);
    let run = |to: &str, repair| {
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: to.into(),
                repair,
                ..opts()
            },
            |_| {},
        )
    };
    r.fail_after(2, 1, RemoteError::Network("before file POST".into()));
    assert!(run("/album", false).is_err());
    let bad = damage_only_pending(&r, state.path());
    append(&r, 2, vec![folder(album, ROOT_ID, "elsewhere")]);
    let other = run("/elsewhere", true).unwrap();
    assert_eq!(other.imported_files, 1);
    assert!(
        other
            .failed
            .iter()
            .any(|p| p.reason.contains(&format!("seq {bad}:"))),
        "{other:?}"
    );
    assert!(run("/album", true).unwrap().is_success());
}

#[test]
fn repair_of_a_diagnosed_child_folder_follows_the_source_and_route_to_a_peer_parent() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let album = random_id().unwrap();
    append(&r, 1, vec![folder(album, ROOT_ID, "album")]);
    put_files(src.path(), &[("trip/photo", b"photo")]);
    let run = |repair| {
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: "/album".into(),
                repair,
                ..opts()
            },
            |_| {},
        )
    };
    r.fail_after(1, 1, RemoteError::Network("before folder POST".into()));
    assert!(run(false).is_err());
    let bad = damage_only_pending(&r, state.path());
    let replacement = random_id().unwrap();
    append(
        &r,
        2,
        vec![
            Op::remove(album, 1),
            folder(replacement, ROOT_ID, "album"),
            folder(random_id().unwrap(), replacement, "trip"),
        ],
    );
    let head = r.log_head().unwrap();
    let blocked = run(false).unwrap();
    assert!(
        blocked
            .failed
            .iter()
            .any(|p| p.reason.contains(&format!("seq {bad}:")))
    );
    assert_eq!(
        r.log_head().unwrap(),
        head,
        "must not publish under a folder reported as failed"
    );
    let fixed = run(true).unwrap();
    assert!(fixed.is_success(), "{fixed:?}");
    assert_eq!((fixed.created_directories, fixed.imported_files), (1, 1));
    assert_eq!(run(false).unwrap().unchanged_files, 1);
}

#[test]
fn an_explicit_folder_diagnosis_does_not_get_stranded_by_a_peer_creation() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let run = |repair| {
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: "/album".into(),
                repair,
                ..opts()
            },
            |_| {},
        )
    };
    r.fail_after(1, 1, RemoteError::Network("before creating --to".into()));
    assert!(run(false).is_err());
    damage_only_pending(&r, state.path());
    append(&r, 1, vec![folder(random_id().unwrap(), ROOT_ID, "album")]);
    let repaired = run(true).unwrap();
    assert!(repaired.is_success(), "{repaired:?}");
    assert!(run(false).unwrap().is_success());
}

#[test]
fn an_older_peer_folder_moved_into_a_failed_explicit_route_allows_repair() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let peer = random_id().unwrap();
    append(&r, 1, vec![folder(peer, ROOT_ID, "other")]);
    put_files(src.path(), &[("photo", b"photo")]);
    let run = |repair| {
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: "/album".into(),
                repair,
                ..opts()
            },
            |_| {},
        )
    };
    r.fail_after(1, 1, RemoteError::Network("cut before folder POST".into()));
    assert!(run(false).is_err());
    let bad = damage_only_pending(&r, state.path());
    assert_eq!(bad, 2);
    append(&r, 2, vec![folder(peer, ROOT_ID, "album")]);
    let repair = run(true).unwrap();
    let again = run(false).unwrap();
    assert!(
        repair.is_success() && again.is_success() && again.unchanged_files == 1,
        "repair: {repair:?}, after: {again:?}"
    );
}

#[test]
fn moving_an_ancestor_onto_the_route_confirms_its_visible_explicit_child() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let peer = random_id().unwrap();
    append(
        &r,
        1,
        vec![
            folder(peer, ROOT_ID, "other"),
            folder(random_id().unwrap(), peer, "trip"),
        ],
    );
    put_files(src.path(), &[("photo", b"original")]);
    let run = |repair| {
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: "/album/trip".into(),
                repair,
                ..opts()
            },
            |_| {},
        )
    };
    r.fail_after(1, 1, RemoteError::Network("cut before folder POST".into()));
    assert!(run(false).is_err());
    damage_only_pending(&r, state.path());
    append(&r, 2, vec![folder(peer, ROOT_ID, "album")]);
    let repaired = run(true).unwrap();
    assert!(repaired.is_success(), "{repaired:?}");
    assert_eq!(
        (repaired.created_directories, repaired.imported_files),
        (0, 1)
    );
    let again = run(false).unwrap();
    assert!(
        again.is_success() && again.unchanged_files == 1,
        "{again:?}"
    );
}

#[test]
fn recreating_a_removed_parent_discharges_a_repaired_child_folder() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let parent = random_id().unwrap();
    append(&r, 1, vec![folder(parent, ROOT_ID, "album")]);
    put_files(src.path(), &[("trip/photo", b"original")]);
    let w = writer(&r);
    let run = |repair| {
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: "/album".into(),
                repair,
                ..opts()
            },
            |_| {},
        )
    };
    r.fail_after(1, 1, RemoteError::Network("lost folder POST".into()));
    assert!(run(false).is_err());
    let (id, sealed): (Id, Vec<u8>) = writer_db(state.path())
        .query_row("SELECT id,sealed FROM pending", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(r.append_log(&id, &sealed, Some(1)).unwrap(), 2);
    r.store_log_payload_unchecked(2, b"damaged".to_vec())
        .unwrap();
    append(&r, 2, vec![Op::remove(parent, 1)]);
    let repaired = run(true).unwrap();
    assert_eq!(
        (repaired.created_directories, repaired.imported_files),
        (2, 1)
    );
    let again = run(false).unwrap();
    assert_eq!(again.unchanged_files, 1);
    assert!(
        repaired.is_success() && again.is_success(),
        "repair: {repaired:?}; next ordinary import: {again:?}"
    );
}

#[test]
fn foreign_removed_ancestor_repair_replays_its_route_and_not_a_namesakes() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let parent = random_id().unwrap();
    append(
        &r,
        1,
        vec![
            folder(parent, ROOT_ID, "first"),
            folder(random_id().unwrap(), parent, "album"),
        ],
    );
    put_files(src.path(), &[("photo", b"original")]);
    let w = writer(&r);
    let import = |to: &str, repair, lose| {
        let cut = std::sync::Once::new();
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: to.into(),
                repair,
                ..opts()
            },
            |p| {
                if lose && p.files_done == 1 {
                    cut.call_once(|| {
                        r.fail_after(0, 1, RemoteError::Network("lost file reply".into()))
                    });
                }
            },
        )
    };
    let deliver = || {
        let (id, bytes, head): (Id, Vec<u8>, [u8; 8]) = writer_db(state.path())
            .query_row("SELECT id,sealed,head FROM pending", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        r.append_log(&id, &bytes, Some(u64::from_be_bytes(head)))
            .unwrap()
    };
    assert!(import("/first/album", false, true).is_err());
    let bad = deliver();
    r.store_log_payload_unchecked(bad, b"damaged".to_vec())
        .unwrap();
    append(&r, 2, vec![Op::remove(parent, 1)]);
    let other = import("/other/album", true, false).unwrap();
    assert_eq!(other.imported_files, 1);
    assert!(
        other
            .failed
            .iter()
            .any(|f| f.reason.contains(&format!("seq {bad}:")))
    );
    assert!(import("/first/album", true, true).is_err());
    let repaired_seq = deliver();
    let fixed = import("/first/album", true, false).unwrap();
    assert!(fixed.is_success(), "{fixed:?}");
    assert_eq!(
        (fixed.unchanged_files, r.log_head().unwrap()),
        (1, repaired_seq)
    );
}

#[test]
fn partial_repair_of_damaged_pending_folders_waits_for_the_original_subtree() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::create_dir_all(src.path().join("album/trip")).unwrap();
    r.fail_after(1, 1, RemoteError::Network("before directory POST".into()));
    assert!(w.import(src.path(), state.path(), &opts(), |_| {}).is_err());
    let (id, sealed): (Id, Vec<u8>) = writer_db(state.path())
        .query_row("SELECT id,sealed FROM pending", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    r.append_log(&id, &sealed, Some(0)).unwrap();
    r.store_log_payload_unchecked(1, b"damaged".to_vec())
        .unwrap();
    let run = |repair| {
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions { repair, ..opts() },
            |_| {},
        )
        .unwrap()
    };
    fs::remove_dir(src.path().join("album/trip")).unwrap();
    let partial = run(true);
    assert_eq!(partial.failed.len(), 1, "{partial:?}");
    assert!(
        partial
            .failed
            .iter()
            .any(|p| p.path == Path::new("album/trip") && p.reason.contains("seq 1"))
    );
    put_files(src.path(), &[("album/trip/photo", b"old")]);
    let head = r.log_head().unwrap();
    assert!(!run(false).is_success());
    assert_eq!(r.log_head().unwrap(), head);
    let repaired = run(true);
    assert!(repaired.is_success(), "{repaired:?}");
    assert_eq!(run(false).unchanged_files, 1);
}

#[test]
fn a_replacement_created_for_another_tree_does_not_discharge_the_original_folder() {
    let r = server();
    let w = writer(&r);
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let state = tempdir().unwrap();
    for root in [&a, &b] {
        fs::create_dir(root.path().join("album")).unwrap();
    }
    let run = |root: &Path, repair| {
        w.import(
            root,
            state.path(),
            &super::ImportOptions { repair, ..opts() },
            |_| {},
        )
    };
    r.fail_after(1, 1, RemoteError::Network("before POST".into()));
    assert!(run(a.path(), false).is_err());
    let (id, sealed): (Id, Vec<u8>) = writer_db(state.path())
        .query_row("SELECT id,sealed FROM pending", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    r.append_log(&id, &sealed, Some(0)).unwrap();
    r.store_log_payload_unchecked(1, b"bad".to_vec()).unwrap();
    let other = run(b.path(), true).unwrap();
    assert_eq!(other.created_directories, 1);
    assert!(
        other
            .failed
            .iter()
            .any(|i| i.path.ends_with("album") && i.reason.contains("seq 1"))
    );
    assert!(!run(a.path(), false).unwrap().is_success());
    let head = r.log_head().unwrap();
    assert!(run(a.path(), true).unwrap().is_success());
    assert_eq!(r.log_head().unwrap(), head, "replacement already exists");
    assert!(run(b.path(), false).unwrap().is_success());
}

#[test]
fn a_foreign_namesake_does_not_repair_an_unreadable_scanned_folder() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    fs::create_dir(src.path().join("album")).unwrap();
    let run = || w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!(run().created_directories, 1);
    assert_eq!(
        append(&r, 1, vec![folder(random_id().unwrap(), ROOT_ID, "album")]),
        2
    );
    r.store_log_payload_unchecked(1, b"damaged".to_vec())
        .unwrap();
    put_files(src.path(), &[("album/only-original", b"new")]);
    let result = run();
    let head = r.log_head().unwrap();
    assert!(
        result.failed.iter().any(|f| f.reason.contains("seq 1")) && head == 2,
        "without repair the historical parent/name is blocked: {result:?}; head={head}"
    );
    for path in ["album", "album/only-original"] {
        assert!(
            result
                .failed
                .iter()
                .any(|i| i.path == Path::new(path) && i.reason.contains("seq 1"))
        );
    }
    let explicit = w
        .import(
            &src.path().join("album"),
            state.path(),
            &super::ImportOptions {
                to: "/album".into(),
                ..opts()
            },
            |_| {},
        )
        .unwrap();
    assert!(explicit.is_success()); // Explicitly addressed the visible foreign node.
    let repaired = w
        .import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                repair: true,
                ..opts()
            },
            |_| {},
        )
        .unwrap();
    assert!(repaired.is_success());
    assert_eq!(
        (repaired.created_directories, repaired.imported_files),
        (1, 1)
    );
    put_files(src.path(), &[("album/next", b"next")]);
    assert_eq!(run().unchanged_files, 1);
    let fx = fixture();
    let key = fx
        .header
        .open_with_recovery_key(&fx.recovery)
        .unwrap()
        .log_key();
    let parent_of_last = |seq| {
        let e = r
            .read_log(seq - 1, 1, 1 << 20)
            .unwrap()
            .entries
            .pop()
            .unwrap();
        let record =
            ssync_format::open_record(&key, fx.header.vault_id(), &e.record_id, &e.payload)
                .unwrap();
        match &record.ops.last().unwrap().kind {
            Some(op::Kind::Put(p)) => p.parent_id.clone(),
            _ => panic!("expected file"),
        }
    };
    let head = r.log_head().unwrap();
    assert_eq!(
        parent_of_last(head),
        parent_of_last(head - 1),
        "keep using the repaired folder, not the foreign primary"
    );
}

#[test]
fn stale_unaccepted_folder_intent_yields_to_concurrent_writer() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("d/pic", b"pic")]);
    let w = writer(&r);
    r.fail_after(1, 1, RemoteError::Network("append not sent".into()));
    assert!(matches!(
        w.import(src.path(), state.path(), &opts(), |_| {}),
        Err(Error::Remote(RemoteError::Network(_)))
    ));
    assert_eq!(r.log_head().unwrap(), 0);
    let foreign = random_id().unwrap();
    assert_eq!(append(&r, 1, vec![folder(foreign, ROOT_ID, "d")]), 1);
    // Retried pending append gets HeadMismatch, then replay sees the other writer's folder.
    let report = writer(&r)
        .import(src.path(), state.path(), &opts(), |_| {})
        .unwrap();
    assert!(report.is_success());
    assert_eq!((report.created_directories, report.imported_files), (0, 1));
    let all = records(&r);
    assert_eq!(all.len(), 2);
    let Some(op::Kind::Put(p)) = &all[1].1.ops[0].kind else {
        panic!("not a put")
    };
    assert_eq!(p.parent_id, foreign);
    assert_eq!(snapshot(&r).len(), 2);
}

#[test]
fn lost_foreign_parent_at_same_head_invalidates_unaccepted_destination() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    append(&r, 1, vec![folder(random_id().unwrap(), ROOT_ID, "album")]);
    put_files(src.path(), &[("p", b"photo")]);
    let options = super::ImportOptions {
        to: "/album".into(),
        ..opts()
    };
    let cut = std::sync::atomic::AtomicBool::new(false);
    assert!(
        writer(&r)
            .import(src.path(), state.path(), &options, |p| {
                if p.files_done == 1 && !cut.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    r.fail_after(0, 1, RemoteError::Network("before post".into()));
                }
            })
            .is_err()
    );
    r.store_log_payload_unchecked(1, b"damaged".to_vec())
        .unwrap();
    let result = writer(&r)
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    assert!(result.is_success());
    assert_eq!(result.created_directories, 1);
    assert_eq!(result.imported_files, 1);
    assert_eq!(
        r.log_head().unwrap(),
        3,
        "do not post an extra file whose missing parent redirects it to root"
    );
}

#[test]
fn replay_accounts_for_removed_ancestors_invalid_ops_and_bad_envelopes() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let hidden = random_id().unwrap();
    let gone = random_id().unwrap();
    let visible = random_id().unwrap();
    append(
        &r,
        1,
        vec![
            folder(hidden, ROOT_ID, "album"),
            folder(gone, hidden, "trip"),
        ],
    );
    append_with(
        &r,
        3,
        vec![
            Op::remove(hidden, 1),
            folder(visible, ROOT_ID, "album"),
            folder(random_id().unwrap(), visible, ".."),
        ],
        peer_record::frame,
    );
    r.append_log(&random_id().unwrap(), b"not authenticated", None)
        .unwrap();
    put_files(src.path(), &[("pic", b"visible")]);
    let mut options = opts();
    options.to = "/album/trip".into();
    let report = writer(&r)
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    assert!(report.is_success());
    assert_eq!(report.created_directories, 1);
    assert_eq!(report.warnings.len(), 3); // counter gap, invalid name, rejected record
    let fx = fixture();
    let key = fx
        .header
        .open_with_recovery_key(&fx.recovery)
        .unwrap()
        .log_key();
    let tail = r.read_log(3, 2, 1 << 20).unwrap();
    assert_eq!(tail.entries.len(), 2);
    let mut parent = visible;
    for e in tail.entries {
        let rec = ssync_format::open_record(&key, fx.header.vault_id(), &e.record_id, &e.payload)
            .unwrap();
        let Some(op::Kind::Put(p)) = &rec.ops[0].kind else {
            panic!("not a put")
        };
        assert_eq!(p.parent_id, parent);
        assert_ne!(p.id, gone);
        parent = p.id.as_slice().try_into().unwrap();
    }
}

#[test]
fn missing_folder_record_does_not_bypass_an_unreadable_file_receipt() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("album/photo", b"family")]);
    let run = || w.import(src.path(), state.path(), &opts(), |_| {});
    assert_eq!(run().unwrap().imported_files, 1);
    assert_eq!(r.log_head().unwrap(), 2); // folder, then file
    for seq in [1, 2] {
        r.store_log_payload_unchecked(seq, b"damaged on disk".to_vec())
            .unwrap();
    }
    let puts = r.call_count(ssync_net::CallKind::PutBlob);
    let result = run().unwrap();
    assert!(
        result
            .failed
            .iter()
            .any(|p| p.path == Path::new("album/photo") && p.reason.contains("seq 2")),
        "lost receipt, no --repair: {result:?}; new PUTs = {}",
        r.call_count(ssync_net::CallKind::PutBlob) - puts
    );
    assert_eq!(r.call_count(ssync_net::CallKind::PutBlob), puts);
}

#[test]
fn changing_import_root_does_not_bypass_unreadable_directory_receipt() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("album/photo", b"photo")]);
    assert!(
        w.import(src.path(), state.path(), &opts(), |_| {})
            .unwrap()
            .is_success()
    );
    r.store_log_payload_unchecked(1, b"damaged".to_vec())
        .unwrap();
    let puts = r.call_count(ssync_net::CallKind::PutBlob);
    // Exact same absolute file, exact same --to + relative destination.
    let options = super::ImportOptions {
        to: "/album".into(),
        ..opts()
    };
    let resumed = w
        .import(&src.path().join("album"), state.path(), &options, |_| {})
        .unwrap();
    assert!(
        !resumed.is_success() && resumed.failed.iter().any(|i| i.reason.contains("seq 1")),
        "automatically repaired without --repair: {resumed:?}, head={}, added_puts={}",
        r.log_head().unwrap(),
        r.call_count(ssync_net::CallKind::PutBlob) - puts
    );
    assert_eq!(r.log_head().unwrap(), 2);
    assert_eq!(puts, r.call_count(ssync_net::CallKind::PutBlob));
}

#[test]
fn missing_explicit_destination_does_not_receive_new_files_at_its_old_id() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let options = super::ImportOptions {
        to: "/album".into(),
        ..opts()
    };
    let run = || {
        w.import(src.path(), state.path(), &options, |_| {})
            .unwrap()
    };
    assert_eq!(run().created_directories, 1);
    let all = records(&r);
    let Some(op::Kind::Put(p)) = &all[0].1.ops[0].kind else {
        panic!("not a put")
    };
    let id: Id = p.id.as_slice().try_into().unwrap();
    // Remote remove doesn't invalidate the authenticated old memory. It does change
    // the visible target of the *new* import. No file has been imported yet.
    append(&r, 1, vec![Op::remove(id, 1)]);
    put_files(src.path(), &[("new", b"new")]);
    let report = run();
    let all = records(&r);
    let Some(op::Kind::Put(f)) = &all.last().unwrap().1.ops[0].kind else {
        panic!("not a put")
    };
    assert_ne!(
        f.parent_id, id,
        "new file of --to /album written under removed folder: {report:?}"
    );
    assert_eq!(report.created_directories, 1);
}

#[test]
fn recreated_external_folder_needs_its_own_file_receipts() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let old = random_id().unwrap();
    append(&r, 1, vec![folder(old, ROOT_ID, "album")]);
    put_files(src.path(), &[("album/p", b"old")]);
    let run = || {
        writer(&r)
            .import(src.path(), state.path(), &opts(), |_| {})
            .unwrap()
    };
    assert_eq!(run().created_directories, 0);
    append(&r, 2, vec![Op::remove(old, 1)]);
    put_files(src.path(), &[("album/n", b"new")]);
    let after = run();
    assert_eq!(
        (
            after.unchanged_files,
            after.imported_files,
            after.created_directories
        ),
        (0, 2, 1)
    );
    assert_eq!(run().unchanged_files, 2);
}

#[test]
fn recreated_destination_does_not_confirm_new_files_in_renamed_original() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let run = |to: &str| {
        writer(&r)
            .import(
                src.path(),
                state.path(),
                &super::ImportOptions {
                    to: to.into(),
                    ..opts()
                },
                |_| {},
            )
            .unwrap()
    };
    assert_eq!(run("/album").created_directories, 1);
    let first = records(&r);
    let Some(op::Kind::Put(p)) = &first[0].1.ops[0].kind else {
        panic!("expected folder")
    };
    let retired = p.id.as_slice().try_into().unwrap();
    append(&r, 1, vec![folder(retired, ROOT_ID, "retired")]);
    put_files(src.path(), &[("photo", b"created after rename")]);
    assert_eq!(run("/album").imported_files, 1);
    let again = run("/retired");
    assert!(
        records(&r).iter().flat_map(|(_, r)| &r.ops).any(|o| {
            matches!(&o.kind, Some(op::Kind::Put(p)) if p.name == "photo" && p.parent_id == retired)
        }),
        "missing /retired/photo: {again:?}"
    );
}

#[test]
fn swapped_folder_names_cannot_swap_or_lose_file_confirmations() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let run = |to: &str| {
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: to.into(),
                ..opts()
            },
            |_| {},
        )
        .unwrap()
    };
    run("/a");
    run("/b");
    let dirs = records(&r);
    let ids: Vec<Id> = dirs
        .iter()
        .map(|(_, rec)| match &rec.ops[0].kind {
            Some(op::Kind::Put(p)) => p.id.as_slice().try_into().unwrap(),
            _ => panic!("expected folder"),
        })
        .collect();
    put_files(src.path(), &[("photo", b"first node only")]);
    assert_eq!(run("/a").imported_files, 1);
    append(
        &r,
        1,
        vec![folder(ids[0], ROOT_ID, "b"), folder(ids[1], ROOT_ID, "a")],
    );
    assert_eq!(run("/b").unchanged_files, 1);
    assert_eq!(run("/a").imported_files, 1);
    let all = records(&r);
    assert!(
        matches!(&all.last().unwrap().1.ops[0].kind, Some(op::Kind::Put(p)) if p.parent_id==ids[1])
    );
    for name in ["/a", "/b"] {
        assert_eq!(run(name).unchanged_files, 1);
    }
}

#[test]
fn renamed_album_recreates_nested_route_with_new_file_receipts() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let run = || {
        writer(&r)
            .import(src.path(), state.path(), &opts(), |_| {})
            .unwrap()
    };
    put_files(src.path(), &[("album/trip/old", b"first")]);
    assert_eq!(run().imported_files, 1);
    let first = records(&r);
    let Some(op::Kind::Put(p)) = &first[0].1.ops[0].kind else {
        panic!("expected folder")
    };
    append(
        &r,
        1,
        vec![folder(
            p.id.as_slice().try_into().unwrap(),
            ROOT_ID,
            "retired",
        )],
    );
    put_files(src.path(), &[("album/trip/new", b"second")]);
    let again = run();
    assert_eq!(
        (
            again.created_directories,
            again.imported_files,
            again.unchanged_files
        ),
        (2, 2, 0)
    );
    let all = records(&r);
    let Some(op::Kind::Put(new_file)) = &all.last().unwrap().1.ops[0].kind else {
        panic!("expected file")
    };
    let Some(op::Kind::Put(new_trip)) = &all[all.len() - 2].1.ops[1].kind else {
        panic!("expected trip folder")
    };
    assert_eq!(new_file.parent_id, new_trip.id);
    assert_eq!(file_info(&r, "old").len(), 2);
    assert_eq!(run().unchanged_files, 2);
}

#[test]
fn reused_created_folder_still_blocks_another_source_tree() {
    let r = server();
    let w = writer(&r);
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(a.path(), &[("album/a", b"a")]);
    put_files(b.path(), &[("album/b", b"b")]);
    symlink("b", b.path().join("album/link")).unwrap();
    let run = |path: &Path, repair: bool| {
        w.import(
            path,
            state.path(),
            &super::ImportOptions { repair, ..opts() },
            |_| {},
        )
        .unwrap()
    };
    assert!(run(a.path(), false).is_success());
    assert!(run(b.path(), false).is_success());
    let head = r.log_head().unwrap();
    let puts = r.call_count(ssync_net::CallKind::PutBlob);
    r.store_log_payload_unchecked(1, b"damaged".to_vec())
        .unwrap();
    let blocked = run(b.path(), false);
    for path in ["album", "album/b", "album/link"] {
        assert!(
            blocked
                .failed
                .iter()
                .any(|p| p.path == Path::new(path) && p.reason.contains("seq 1"))
        );
    }
    assert_eq!(r.log_head().unwrap(), head);
    assert_eq!(r.call_count(ssync_net::CallKind::PutBlob), puts);
    assert!(run(b.path(), true).is_success());
    assert_eq!(run(b.path(), true).unchanged_files, 1);
}

#[test]
fn ambiguous_destination_does_not_publish_an_unaccepted_intent() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    append(
        &r,
        1,
        vec![
            folder([1; 16], ROOT_ID, "album"),
            folder([2; 16], ROOT_ID, "album"),
            folder([3; 16], ROOT_ID, "album (2)"),
        ],
    );
    put_files(src.path(), &[("photo", b"family")]);
    let cut = std::sync::atomic::AtomicBool::new(false);
    assert!(
        w.import(src.path(), state.path(), &opts(), |p| {
            if p.files_done == 1 && !cut.swap(true, std::sync::atomic::Ordering::SeqCst) {
                r.fail_after(0, 1, RemoteError::Network("before append".into()));
            }
        })
        .is_err()
    );
    assert_eq!(r.log_head().unwrap(), 1);
    let o = super::ImportOptions {
        to: "/album (2)".into(),
        ..opts()
    };
    assert!(
        matches!(w.import(src.path(), state.path(), &o, |_| {}), Err(Error::Argument(msg)) if msg.contains("ambiguous"))
    );
    assert_eq!(
        r.log_head().unwrap(),
        1,
        "ambiguous invocation changed server head"
    );
}

#[test]
fn truncated_existing_writer_db_is_not_reinitialized() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("pic", b"family photo")]);
    w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    let head = r.log_head().unwrap();
    let db = state.path().join("writer.db");
    assert!(db.metadata().unwrap().len() > 0);
    fs::OpenOptions::new()
        .write(true)
        .open(&db)
        .unwrap()
        .set_len(0)
        .unwrap();
    let result = w.import(src.path(), state.path(), &opts(), |_| {});
    assert!(
        result.is_err(),
        "damaged writer.db accepted; head {head} -> {}, report {result:?}",
        r.log_head().unwrap()
    );
    assert_eq!(r.log_head().unwrap(), head);
    assert_eq!(db.metadata().unwrap().len(), 0);
}

#[test]
fn reject_old_writer_schema_before_sending_a_directory_append() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let run = || w.import(src.path(), state.path(), &opts(), |_| {});
    assert!(run().unwrap().is_success());
    // Same table names as today; columns as of c3e30f8.
    writer_db(state.path())
        .execute_batch(
            "ALTER TABLE staging DROP COLUMN identity;
        ALTER TABLE imported DROP COLUMN seq; ALTER TABLE imported DROP COLUMN record;",
        )
        .unwrap();
    fs::create_dir(src.path().join("new-folder")).unwrap();
    let result = run();
    assert!(result.is_err());
    assert_eq!(
        r.log_head().unwrap(),
        0,
        "unsupported DB still published a record: {result:?}"
    );
}

#[test]
fn explicit_display_path_preserves_the_scanned_folders_file_receipts() {
    let r = server();
    let old = tempdir().unwrap();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let w = writer(&r);
    put_files(old.path(), &[("album", b"older file")]);
    w.import(old.path(), state.path(), &opts(), |_| {}).unwrap();
    put_files(src.path(), &[("album/p", b"original photo")]);
    let first = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!((first.created_directories, first.imported_files), (1, 1));
    let seq = r.log_head().unwrap();
    r.store_log_payload_unchecked(seq, b"damaged file record".to_vec())
        .unwrap();
    let report = w
        .import(
            &src.path().join("album"),
            state.path(),
            &super::ImportOptions {
                to: "/album (2)".into(),
                ..opts()
            },
            |_| {},
        )
        .unwrap();
    assert!(
        !report.is_success() && r.log_head().unwrap() == seq,
        "same source and destination, but bypassed damaged seq {seq}: {report:?}; head={}",
        r.log_head().unwrap()
    );
}

#[test]
fn import_to_display_path_uses_the_second_directory() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let a = random_id().unwrap();
    let b = random_id().unwrap();
    append(&r, 1, vec![folder(a, ROOT_ID, "album")]);
    append(&r, 2, vec![folder(b, ROOT_ID, "album")]);
    put_files(src.path(), &[("new", b"new")]);
    let mut options = opts();
    options.to = "/album (2)".into();
    let report = writer(&r)
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    assert!(report.is_success());
    assert_eq!(report.created_directories, 0, "album (2) already exists");
    let all = records(&r);
    let Some(op::Kind::Put(p)) = &all.last().unwrap().1.ops[0].kind else {
        panic!("not a put")
    };
    assert_eq!(p.parent_id, b);
}

#[test]
fn to_treats_restore_hex_suffixes_literally_and_distinguishes_case() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("photo", b"photo")]);
    let folders = [
        ("album", [0xab; 16]),
        ("album [abababab]", [2; 16]),
        ("Album [abababab]", [3; 16]),
    ];
    append(
        &r,
        1,
        folders
            .iter()
            .map(|(name, id)| folder(*id, ROOT_ID, name))
            .collect(),
    );
    let w = writer(&r);
    for (name, id) in folders {
        let options = super::ImportOptions {
            to: format!("/{name}"),
            ..opts()
        };
        let run = || {
            w.import(src.path(), state.path(), &options, |_| {})
                .unwrap()
        };
        let report = run();
        assert!(report.is_success());
        assert_eq!((report.created_directories, report.imported_files), (0, 1));
        let all = records(&r);
        assert!(
            matches!(&all.last().unwrap().1.ops[0].kind, Some(op::Kind::Put(p)) if p.parent_id == id)
        );
        assert_eq!(run().unchanged_files, 1);
    }
}

#[test]
fn two_existing_folder_ids_do_not_share_receipts_when_display_ranks_change() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let a = random_id().unwrap();
    let b = random_id().unwrap();
    append(&r, 1, vec![folder(a, ROOT_ID, "album")]);
    append(&r, 2, vec![folder(b, ROOT_ID, "album")]);
    put_files(src.path(), &[("p", b"photo")]);
    let run = || {
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: "/album".into(),
                ..opts()
            },
            |_| {},
        )
        .unwrap()
    };
    assert_eq!(run().imported_files, 1);
    append(&r, 3, vec![Op::remove(a, 1)]);
    assert_eq!(
        run().imported_files,
        1,
        "path now resolves to a different pre-existing folder"
    );
    assert_eq!(run().unchanged_files, 1);
}

#[test]
fn to_display_path_distinguishes_files_directories_and_literal_suffixes() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("album", b"file first")]);
    let w = writer(&r);
    w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    let second = random_id().unwrap();
    append(&r, 1, vec![folder(second, ROOT_ID, "album")]);
    let dest = |to: &str| {
        w.import(
            src.path(),
            state.path(),
            &super::ImportOptions {
                to: to.into(),
                ..opts()
            },
            |_| {},
        )
    };
    assert!(matches!(dest("/album"), Err(Error::Argument(_))));
    let report = dest("/album (2)").unwrap();
    assert_eq!(report.created_directories, 0);
    assert_eq!(report.imported_files, 1);
    append(
        &r,
        2,
        vec![folder(random_id().unwrap(), ROOT_ID, "album (2)")],
    );
    let head = r.log_head().unwrap();
    assert!(matches!(dest("/album (2)"), Err(Error::Argument(_))));
    assert_eq!(r.log_head().unwrap(), head);
}

#[test]
fn state_links_are_rejected_without_modifying_source() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let photo = src.path().join("only-copy");
    fs::write(&photo, b"private original").unwrap();
    fs::set_permissions(&photo, fs::Permissions::from_mode(0o600)).unwrap();
    let db = state.path().join("writer.db");
    symlink(&photo, &db).unwrap();
    assert!(w.import(src.path(), state.path(), &opts(), |_| {}).is_err());
    fs::remove_file(&db).unwrap();
    fs::hard_link(&photo, &db).unwrap();
    assert!(w.import(src.path(), state.path(), &opts(), |_| {}).is_err());
    assert_eq!(fs::read(&photo).unwrap(), b"private original");
    assert_eq!(r.log_head().unwrap(), 0);
}

#[test]
fn interrupted_group_transactions_never_publish_partial_receipts() {
    // Each statement boundary of the prepare/publish transactions, including a partially
    // populated group. Force rollback just as reopening after a crash must do. Network cuts
    // before POST and after acceptance are covered separately in faults.rs.
    for (statement, accepted) in [
        ("AFTER INSERT ON pending", false),
        (
            "AFTER INSERT ON receipts WHEN (SELECT count(*) FROM receipts)=2",
            false,
        ),
        (
            "AFTER INSERT ON imported WHEN (SELECT count(*) FROM imported)=2",
            true,
        ),
        ("AFTER DELETE ON staging", true),
        ("AFTER DELETE ON pending", true),
    ] {
        let r = server();
        let src = tempdir().unwrap();
        let state = tempdir().unwrap();
        let run = || writer(&r).import(src.path(), state.path(), &opts(), |_| {});
        run().unwrap();
        put_files(
            src.path(),
            &[("a", b"first"), ("b", b"second"), ("c", b"third")],
        );
        writer_db(state.path())
            .execute_batch(&format!(
                "CREATE TRIGGER cut {statement} BEGIN SELECT raise(ABORT,'crash'); END;"
            ))
            .unwrap();
        assert!(matches!(run(), Err(Error::Database(_))), "{statement}");
        assert_eq!(r.log_head().unwrap(), u64::from(accepted));
        let db = writer_db(state.path());
        let count = |sql| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(count("SELECT count(*) FROM imported"), 0);
        assert_eq!(count("SELECT count(*) FROM pending"), i64::from(accepted));
        assert_eq!(
            count("SELECT count(*) FROM receipts"),
            3 * i64::from(accepted)
        );
        db.execute_batch("DROP TRIGGER cut").unwrap();
        drop(db);
        assert!(run().unwrap().is_success());
        assert_eq!(run().unwrap().unchanged_files, 3);
        assert_eq!(r.log_head().unwrap(), 1);
        assert_eq!(snapshot(&r).len(), 3);
    }
}

#[test]
fn record_byte_limit_rollover_precedes_op_limit() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    // device_name is an informational protobuf string. Bring a real record close to the
    // byte limit without fabricating half a terabyte of content/chunk references.
    let mut options = opts();
    options.device_name = "a".repeat(MAX_RECORD_PLAINTEXT - 1000);
    for n in 0..25 {
        fs::create_dir(src.path().join(format!("dir-{n:04}"))).unwrap();
    }
    let report = w
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    assert!(report.is_success());
    assert_eq!(report.created_directories, 25);
    let all = records(&r);
    assert!(all.len() > 1);
    assert_eq!(all.iter().map(|(_, r)| r.ops.len()).sum::<usize>(), 25);
}

#[test]
fn pre_read_inode_replacement_does_not_spend_the_retry_for_an_unstable_read() {
    let r = server();
    let state = tempdir().unwrap();
    let src = tempdir().unwrap();
    let file = src.path().join("photo");
    fs::write(&file, b"scanned").unwrap();
    let replacement = src.path().join("not_scanned");
    let replace = std::sync::Once::new();
    let grow = std::sync::Once::new();
    let result = writer(&r)
        .import(src.path(), state.path(), &opts(), |p| {
            if p.totals_known {
                replace.call_once(|| {
                    fs::write(&replacement, b"first read").unwrap();
                    fs::rename(&replacement, &file).unwrap();
                });
            }
            if p.bytes_read != 0 {
                grow.call_once(|| {
                    fs::write(&file, b"stable after a single unstable read").unwrap()
                });
            }
        })
        .unwrap();
    assert!(replace.is_completed() && grow.is_completed());
    assert_eq!(result.imported_files, 1, "stable on retry: {result:?}");
    assert!(result.is_success());
}

#[test]
fn replacement_while_preparing_the_first_read_also_keeps_the_read_retry() {
    let r = server();
    let src = tempdir().unwrap();
    let dir = tempdir().unwrap();
    let file = src.path().join("photo");
    fs::write(&file, b"old").unwrap();
    let swap = std::sync::Once::new();
    let change = std::sync::Once::new();
    let replacement = b"longer replacement";
    let report = writer(&r)
        .import(src.path(), dir.path(), &opts(), |p| {
            if p.current_file.is_some() && p.current_bytes == 0 {
                swap.call_once(|| {
                    let tmp = src.path().join("tmp");
                    fs::write(&tmp, replacement).unwrap();
                    fs::rename(tmp, &file).unwrap();
                });
            }
            if p.current_bytes == replacement.len() as u64 {
                change.call_once(|| fs::write(&file, b"stable now").unwrap());
            }
        })
        .unwrap();
    assert!(swap.is_completed() && change.is_completed());
    assert_eq!(report.imported_files, 1, "{report:?}");
    assert_eq!(decrypt(&r, &file_info(&r, "photo")[0]), b"stable now");
}

#[test]
fn moving_the_source_root_imports_new_absolute_paths() {
    let r = server();
    let w = writer(&r);
    let parent = tempdir().unwrap();
    let before = parent.path().join("before");
    let after = parent.path().join("after");
    let state = tempdir().unwrap();
    put_files(&before, &[("a/pic", b"photo")]);
    let first = w.import(&before, state.path(), &opts(), |_| {}).unwrap();
    assert_eq!(first.imported_files, 1);
    let head = r.log_head().unwrap();
    fs::rename(&before, &after).unwrap();
    let second = w.import(&after, state.path(), &opts(), |_| {}).unwrap();
    assert!(second.is_success());
    assert_eq!((second.unchanged_files, second.imported_files), (0, 1));
    assert_eq!(r.log_head().unwrap(), head + 1);
    assert_eq!(file_info(&r, "pic").len(), 2);
}

#[test]
fn version_comparison_keeps_full_mtime_precision() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = src.path().join("v");
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let import = |v: &[u8], ns| {
        fs::write(&path, v).unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(t + std::time::Duration::from_nanos(ns))
            .unwrap();
        let r = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
        assert_eq!(r.imported_files, 1);
    };
    import(b"one", 100);
    import(b"two", 900);
    let f = file_info(&r, "v");
    assert_eq!(f.len(), 2);
    assert_eq!(decrypt(&r, &f[0]), b"one");
    assert_eq!(decrypt(&r, &f[1]), b"two");
}

#[test]
fn post_normalization_invalid_name_is_reported_and_rest_is_imported() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    // U+0344 expands in NFC (composition exclusion). 165 bytes -> 275. Separate
    // the combining marks so this is also a legal APFS source filename.
    let bad = "0\u{344}".repeat(55);
    fs::write(src.path().join(&bad), b"invalid name").unwrap();
    put_files(src.path(), &[("good", b"good")]);
    let report = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.imported_files, 1);
    assert_eq!(report.failed[0].reason, "invalid name");
    assert_eq!(
        snapshot(&r).get(Path::new("/good")),
        Some(&Item::File(b"good".to_vec()))
    );
}

/// Reviewer (w13): the falling-head snapshot is a read transaction held for the whole run, so
/// SQLite can never restart the write-ahead log; writer.db-wal grows with every staged file.
#[test]
fn the_write_ahead_log_does_not_grow_with_the_number_of_files_in_one_run() {
    let peak = |n: usize| {
        let r = server();
        let src = tempdir().unwrap();
        let state = tempdir().unwrap();
        for i in 0..n {
            fs::write(src.path().join(format!("f{i:05}")), i.to_string()).unwrap();
        }
        let wal = state.path().join("writer.db-wal");
        let max = std::sync::atomic::AtomicU64::new(0);
        let started = std::time::Instant::now();
        let report = writer(&r)
            .import(src.path(), state.path(), &opts(), |_| {
                let len = fs::metadata(&wal).map_or(0, |m| m.len());
                max.fetch_max(len, std::sync::atomic::Ordering::Relaxed);
            })
            .unwrap();
        assert_eq!(report.imported_files, n as u64);
        let db = fs::metadata(state.path().join("writer.db")).unwrap().len();
        let ms_per_file = started.elapsed().as_secs_f64() * 1000. / n as f64;
        let peak = max.into_inner();
        eprintln!("{n} files: {ms_per_file:.4} ms/file, peak WAL {peak} bytes");
        (peak, db)
    };
    let (small, small_db) = peak(500);
    peak(4000);
    let (large, large_db) = peak(16000);
    eprintln!("wal peak: 500 files {small} (db {small_db}); 16000 files {large} (db {large_db})");
    // SQLite's default auto-checkpoint keeps a WAL near 4 MiB when no reader pins it.
    assert!(
        large < 16 << 20,
        "writer.db-wal peaked at {large} bytes for 16000 files, {small} for 500"
    );
}

/// Reviewer (w13): two left-over records name the same source file. The first one's POST was
/// still in flight and landed; the second one's POST was lost. The next run finds the first
/// in the log and must count the file as imported, whatever order it looks at the two in.
#[test]
fn a_landed_record_is_not_undone_by_a_second_lost_record_for_the_same_file() {
    for round in 0..24 {
        let r = server();
        let src = tempdir().unwrap();
        let state = tempdir().unwrap();
        put_files(src.path(), &[("photo", b"original")]);
        interrupt_before_post(&r, src.path(), state.path());
        let (id, sealed): (Id, Vec<u8>) = writer_db(state.path())
            .query_row("SELECT id,sealed FROM pending", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        let once = std::sync::Once::new();
        let second = writer(&r).import(src.path(), state.path(), &opts(), |p| {
            if p.files_done == 1 {
                once.call_once(|| {
                    assert_eq!(r.append_log(&id, &sealed, Some(0)).unwrap(), 1);
                    r.fail_after(0, 1, RemoteError::Network("reply lost".into()));
                });
            }
        });
        assert!(
            matches!(second, Err(Error::Remote(RemoteError::Network(_)))),
            "{second:?}"
        );
        assert_eq!(r.log_head().unwrap(), 1);
        let third = writer(&r)
            .import(src.path(), state.path(), &opts(), |_| {})
            .unwrap();
        assert!(
            third.is_success() && third.imported_files == 0 && r.log_head().unwrap() == 1,
            "round {round}: the file is in the log twice: head={} {third:?}",
            r.log_head().unwrap()
        );
    }
}
