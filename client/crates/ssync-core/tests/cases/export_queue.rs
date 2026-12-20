//! Durable export queue (CLIENT_API §7.1 export half): version-bound file and
//! tree jobs, streamed feeder pages, staged-prefix resume after a kill without
//! refetching, destination identity pinning, entry-level source failures,
//! publication without replacement, driver exclusion, policy and lock.
use super::*;
use ssync_core::{
    CancelToken, ExportKind, SsyncError, TransferPolicy, TransferProgress, TransferState,
};
use ssync_net::{CallKind, Remote};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    thread,
    time::Duration,
};

const W: usize = fmt::blob::WRITER_CHUNK_SIZE as usize;
const TEN: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Log(Mutex<Vec<(u64, u64)>>);
impl TransferProgress for Log {
    fn on_progress(&self, done: u64, total: u64) {
        self.0.lock().unwrap().push((done, total));
    }
}
fn run(v: &Vault, max_jobs: u32) -> ssync_core::Result<u32> {
    v.export_run_queue(max_jobs, &Log::default(), &CancelToken::new())
}
fn job(v: &Vault, id: u64) -> ssync_core::ExportJob {
    v.export_list(0, 1000)
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .unwrap()
}
fn configured(f: &Fixture, remote: impl Remote + 'static) -> Vault {
    let v = f.open_remote(remote);
    v.configure(URL.into(), TOKEN.into(), "export-test".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v
}
fn dest(f: &Fixture, name: &str) -> PathBuf {
    let p = f.tmp.path().join(name);
    fs::create_dir(&p).unwrap();
    p
}
fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for (rel, path) in walk(root, "") {
        out.insert(rel, fs::read(path).unwrap());
    }
    out
}
fn walk(root: &Path, prefix: &str) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for e in fs::read_dir(root).unwrap() {
        let e = e.unwrap();
        let rel = if prefix.is_empty() {
            e.file_name().to_string_lossy().into_owned()
        } else {
            format!("{prefix}/{}", e.file_name().to_string_lossy())
        };
        if e.file_type().unwrap().is_dir() {
            out.extend(walk(&e.path(), &rel));
        } else {
            out.push((rel, e.path()));
        }
    }
    out
}
fn large(chunks: usize, seed: u8) -> Vec<u8> {
    (0..chunks * W + 1000)
        .map(|i| ((i.wrapping_mul(seed as usize) + i) % 251) as u8)
        .collect()
}
/// Seals `plain` in writer-sized chunks (what `upload_stream` produces), so a
/// file of `n` writer chunks has `n + 1` blobs and spans several windows.
fn info_w(f: &Fixture, plain: &[u8]) -> FileInfo {
    let key = FileKey::generate().unwrap();
    let mut ids = Vec::new();
    for (i, p) in plain.chunks(W).enumerate() {
        let blob = fmt::seal_chunk(&key, i as u64, plain.len() as u64, W as u32, p).unwrap();
        let id = fmt::blob_id(&blob);
        f.remote.put_blob(&id, &blob).unwrap();
        ids.extend_from_slice(&id);
    }
    FileInfo {
        format_version: 0,
        key_slots: Vec::new(),
        chunk_key_slots: Vec::new(),
        size: plain.len() as u64,
        content_hash: fmt::content_hash(plain).to_vec(),
        file_key: key.as_bytes().to_vec(),
        chunk_size: W as u32,
        chunk_ids: ids,
        thumb: None,
        media: None,
        chunk_lengths: Vec::new(),
    }
}
fn at_rest_contains(f: &Fixture, needle: &[u8]) -> bool {
    ["store.db", "store.db-wal", "store.db-shm"]
        .iter()
        .filter_map(|n| fs::read(f.tmp.path().join("data").join(n)).ok())
        .any(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
}
fn album(f: &Fixture, big: &[u8], small: &[(&str, &[u8])]) -> Vec<(String, Vec<u8>)> {
    // album(1) holds big.bin(10) and two folders a(2), b(3) with small files.
    let mut ops = vec![dir(1, 0, "album"), dir(2, 1, "a"), dir(3, 1, "b")];
    let big_info = info_w(f, big);
    let mut expected = vec![("big.bin".to_string(), big.to_vec())];
    ops.push(file(10, 1, "big.bin", big_info));
    for (i, (name, bytes)) in small.iter().enumerate() {
        let parent = if i % 2 == 0 { 2 } else { 3 };
        let folder = if parent == 2 { "a" } else { "b" };
        ops.push(file(20 + i as u64, parent, name, f.info(bytes, None)));
        expected.push((format!("{folder}/{name}"), bytes.to_vec()));
    }
    f.append(ops);
    expected
}

#[test]
fn file_job_is_durable_version_bound_and_publishes_without_replacement() {
    let (f, v) = Fixture::configured();
    let plain = b"export me".to_vec();
    f.append(vec![
        dir(1, 0, "folder"),
        file(10, 1, "note.txt", f.info(&plain, None)),
    ]);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    let out_s = out.to_str().unwrap().to_owned();
    // Validation mirrors browsing and the export destination rules.
    assert!(matches!(
        v.export_enqueue_file(text(1), out_s.clone(), None),
        Err(SsyncError::InvalidArgument(_))
    ));
    assert_eq!(
        v.export_enqueue_file(text(99), out_s.clone(), None),
        Err(SsyncError::NotFound)
    );
    let inside = f.tmp.path().join("data").join("x");
    fs::create_dir(&inside).unwrap();
    assert!(matches!(
        v.export_enqueue_file(text(10), inside.to_str().unwrap().into(), None),
        Err(SsyncError::InvalidArgument(_))
    ));
    let cache_inside = f.tmp.path().join("cache").join("y");
    fs::create_dir(&cache_inside).unwrap();
    assert!(matches!(
        v.export_enqueue_file(text(10), cache_inside.to_str().unwrap().into(), None),
        Err(SsyncError::InvalidArgument(_))
    ));
    let missing = f.tmp.path().join("missing");
    assert!(
        v.export_enqueue_file(text(10), missing.to_str().unwrap().into(), None)
            .is_err()
    );
    for bad in ["", ".", "..", "a/b"] {
        assert!(matches!(
            v.export_enqueue_file(text(10), out_s.clone(), Some(bad.into())),
            Err(SsyncError::InvalidArgument(_))
        ));
    }
    let id = v
        .export_enqueue_file(text(10), out_s.clone(), None)
        .unwrap();
    let j = job(&v, id);
    assert_eq!(
        (
            j.kind,
            j.state,
            j.feeding,
            j.name.as_str(),
            j.dest_dir.as_str()
        ),
        (
            ExportKind::File,
            TransferState::Queued,
            false,
            "note.txt",
            out_s.as_str()
        )
    );
    assert_eq!(
        (j.files_total, j.files_done, j.bytes_total, j.bytes_done),
        (1, 0, 9, 0)
    );
    assert_eq!(j.node_id, text(10));
    assert!(matches!(
        v.export_list(0, 1001),
        Err(SsyncError::InvalidArgument(_))
    ));
    // The destination path and name live only inside the encrypted store.
    assert!(!at_rest_contains(&f, out_s.as_bytes()));
    assert!(!at_rest_contains(&f, b"note.txt"));
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 0);
    let progress = Log::default();
    assert_eq!(
        v.export_run_queue(10, &progress, &CancelToken::new())
            .unwrap(),
        1
    );
    assert_eq!(fs::read(out.join("note.txt")).unwrap(), plain);
    let j = job(&v, id);
    assert_eq!(
        (j.state, j.files_done, j.bytes_done, j.error.as_ref()),
        (TransferState::Done, 1, 9, None)
    );
    assert_eq!(progress.0.lock().unwrap().last(), Some(&(9, 9)));
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 1);
    assert_eq!(run(&v, 10).unwrap(), 0, "an empty queue is a no-op");
    // An existing name is never replaced, even for the same file: the second
    // export lands under its alternate, and a third has nowhere to go.
    let again = v
        .export_enqueue_file(text(10), out_s.clone(), None)
        .unwrap();
    assert_eq!(run(&v, 10).unwrap(), 1);
    assert_eq!(job(&v, again).state, TransferState::Done);
    let alt = format!("note.txt [{}]", &text(10)[..8]);
    assert_eq!(fs::read(out.join(&alt)).unwrap(), plain);
    let third = v
        .export_enqueue_file(text(10), out_s.clone(), None)
        .unwrap();
    assert_eq!(run(&v, 10).unwrap(), 0);
    let j = job(&v, third);
    assert_eq!(j.state, TransferState::Failed);
    assert!(
        j.error.as_deref().unwrap().contains("already exists"),
        "{j:?}"
    );
    assert_eq!(fs::read(out.join("note.txt")).unwrap(), plain);
    // Nothing else was left in the destination: no staging file survives.
    // Its staging file stays until the job is forgotten.
    assert_eq!(fs::read_dir(&out).unwrap().count(), 3);
    // Terminal rows stay until removed; unknown ids are NotFound.
    v.export_cancel(id).unwrap();
    assert_eq!(job(&v, id).state, TransferState::Done);
    v.export_remove(id).unwrap();
    v.export_remove(again).unwrap();
    v.export_remove(third).unwrap();
    assert!(v.export_list(0, 10).unwrap().is_empty());
    assert_eq!(fs::read_dir(&out).unwrap().count(), 2);
    assert_eq!(v.export_remove(id), Err(SsyncError::NotFound));
    assert_eq!(v.export_resume(id), Err(SsyncError::NotFound));
    assert_eq!(
        fs::read(out.join("note.txt")).unwrap(),
        plain,
        "outputs stay"
    );
}

#[test]
fn a_source_changed_after_feeding_fails_only_its_entry_and_keeps_the_tree_unpublished() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = configured(&f, gate.remote(f.remote.clone()));
    let a = b"version one".to_vec();
    let b = b"bee".to_vec();
    let c = b"sea".to_vec();
    f.append(vec![
        dir(1, 0, "album"),
        file(10, 1, "a.txt", f.info(&a, None)),
        file(11, 1, "b.txt", f.info(&b, None)),
        file(12, 1, "c.txt", f.info(&c, None)),
    ]);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    let id = v
        .export_enqueue_tree(text(1), out.to_str().unwrap().into(), None)
        .unwrap();
    let j = job(&v, id);
    assert_eq!(
        (
            j.kind,
            j.state,
            j.feeding,
            j.name.as_str(),
            j.node_id.as_str()
        ),
        (
            ExportKind::Tree,
            TransferState::Queued,
            true,
            "album",
            text(1).as_str()
        )
    );
    assert_eq!((j.files_total, j.bytes_total), (0, 0), "nothing fed yet");
    // The folder is fed, then a.txt's chunk is in flight when the vault changes:
    // a gets a new version and b is deleted after both were bound.
    let edited = b"version two, longer".to_vec();
    thread::scope(|s| {
        let worker = s.spawn(|| v.export_run_queue(10, &Log::default(), &CancelToken::new()));
        let events = gate.arm(&[CallKind::GetBlob]);
        let held = events.recv_timeout(TEN).unwrap().1;
        gate.disarm();
        assert_eq!(job(&v, id).files_total, 3);
        f.append(vec![file(10, 1, "a.txt", f.info(&edited, None))]);
        v.sync_now().unwrap();
        v.delete_nodes(vec![text(11)]).unwrap();
        held.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), Ok(0));
    });
    let j = job(&v, id);
    assert_eq!(j.state, TransferState::Failed, "{j:?}");
    assert_eq!(
        (j.feeding, j.files_total, j.files_done, j.files_failed),
        (false, 3, 2, 1)
    );
    assert!(
        j.error.as_deref().unwrap().contains("1 file(s) failed"),
        "{j:?}"
    );
    // Not published: the name is absent; the hidden staging tree holds the two
    // finished files, a.txt as the version that was fed.
    assert!(!out.join("album").exists());
    let staged: Vec<_> = fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".ssync-export-"))
        .collect();
    assert_eq!(staged.len(), 1);
    let staging = out.join(&staged[0]);
    assert_eq!(fs::read(staging.join("a.txt")).unwrap(), a);
    assert_eq!(fs::read(staging.join("c.txt")).unwrap(), c);
    assert_eq!(fs::read_dir(&staging).unwrap().count(), 2);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 2);
    // Resume retries the failed entry; b is still gone, so nothing is published.
    v.export_resume(id).unwrap();
    assert_eq!(job(&v, id).state, TransferState::Queued);
    assert_eq!(run(&v, 10).unwrap(), 0);
    assert_eq!(job(&v, id).state, TransferState::Failed);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 2);
    assert!(!out.join("album").exists());
    // Forgetting the job removes its staging tree and nothing else.
    v.export_remove(id).unwrap();
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}

#[test]
fn tree_export_streams_pages_publishes_complete_and_resumes_without_refetching() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = configured(&f, gate.remote(f.remote.clone()));
    let big = large(5, 9); // 6 chunks: two windows
    let small: Vec<(&str, &[u8])> = (0..600)
        .map(|i| {
            let name = Box::leak(format!("f{i:04}.txt").into_boxed_str());
            (
                name as &str,
                Box::leak(vec![(i % 251) as u8; 100 + i % 7].into_boxed_slice()) as &[u8],
            )
        })
        .collect();
    let expected = album(&f, &big, &small);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    let out_s = out.to_str().unwrap().to_owned();
    let id = v.export_enqueue_tree(text(1), out_s, None).unwrap();
    assert_eq!(job(&v, id).files_total, 0);
    // Hold every blob reply: the first six are big.bin's two windows.
    let cancel = CancelToken::new();
    let events = gate.arm(&[CallKind::GetBlob]);
    let first = thread::scope(|s| {
        let worker = s.spawn(|| v.export_run_queue(10, &Log::default(), &cancel));
        for i in 0..4 {
            let Ok(e) = events.recv_timeout(TEN) else {
                cancel.cancel();
                gate.disarm();
                panic!(
                    "no event {i}; worker: {:?}; job: {:?}",
                    worker.join().unwrap(),
                    job(&v, id)
                );
            };
            e.1.send(()).unwrap();
        }
        let held: Vec<_> = (0..2)
            .map(|_| events.recv_timeout(TEN).unwrap().1)
            .collect();
        cancel.cancel();
        gate.disarm();
        for h in held {
            h.send(()).unwrap();
        }
        worker.join().unwrap()
    });
    assert_eq!(first, Err(SsyncError::Cancelled));
    let j = job(&v, id);
    assert_eq!(
        (j.state, j.files_total, j.bytes_done),
        (TransferState::Queued, 1, (4 * W) as u64)
    );
    assert!(!out.join("album").exists());
    let staging = fs::read_dir(&out)
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".ssync-export-")
        })
        .map(|e| e.path())
        .expect("staging tree");
    let part = fs::read_dir(&staging)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(part.extension().unwrap(), "part");
    assert_eq!(fs::metadata(&part).unwrap().len(), (4 * W) as u64);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 6);
    // Process death, cold restart, empty cache: the staged prefix is trusted.
    let key = v.export_session_key().unwrap();
    drop(v);
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.unlock_with_session_key(key).unwrap();
    v.clear_cache().unwrap();
    let progress = Log::default();
    assert_eq!(
        v.export_run_queue(10, &progress, &CancelToken::new())
            .unwrap(),
        1
    );
    let j = job(&v, id);
    assert_eq!(
        (
            j.state,
            j.feeding,
            j.files_total,
            j.files_done,
            j.files_failed
        ),
        (TransferState::Done, false, 601, 601, 0)
    );
    assert_eq!(j.bytes_done, j.bytes_total);
    // The cancelled window is fetched again; the staged prefix is not.
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 6 + 2 + 600);
    assert_eq!(tree(&out.join("album")), expected.into_iter().collect());
    assert_eq!(fs::read_dir(&out).unwrap().count(), 1, "staging went away");
    let events = progress.0.lock().unwrap().clone();
    assert!(events.iter().all(|&(d, t)| d <= t));
    assert!(events.windows(2).all(|w| w[0].0 <= w[1].0));
    assert_eq!(events.last(), Some(&(j.bytes_total, j.bytes_total)));
    // Settled: every entry published, the job marked published.
    let (pending, failed, published, feeding): (i64, i64, i64, i64) = f
        .db()
        .query_row(
            "SELECT (SELECT count(*) FROM export_entries WHERE job=?1 AND state=0),
                    (SELECT count(*) FROM export_entries WHERE job=?1 AND state=2),
                    (SELECT published FROM export_jobs WHERE id=?1),
                    (SELECT feeding FROM export_jobs WHERE id=?1)",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!((pending, failed, published, feeding), (0, 0, 1, 0));
}

#[test]
fn focus_switch_preempts_export_at_the_window_boundary_and_preserves_prefix() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = configured(&f, gate.remote(f.remote.clone()));
    let big = vec![41; 5 * CS + 1];
    f.append(vec![
        dir(1, 0, "a"),
        dir(2, 0, "b"),
        dir(3, 1, "nested"),
        file(10, 3, "a.bin", f.info(&big, None)),
        file(20, 2, "b.bin", f.info(b"b", None)),
    ]);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    let out_s = out.to_str().unwrap().to_owned();
    // B is older, so only live subtree priority can dispatch A first.
    let b = v.export_enqueue_tree(text(2), out_s.clone(), None).unwrap();
    let a = v.export_enqueue_file(text(10), out_s, None).unwrap();
    v.set_active_folder(Some(id(1))).unwrap();
    thread::scope(|s| {
        let events = gate.arm(&[CallKind::GetBlob]);
        let worker = s.spawn(|| run(&v, 1));
        let held: Vec<_> = (0..4)
            .map(|_| events.recv_timeout(TEN).unwrap().1)
            .collect();
        assert_eq!(job(&v, a).state, TransferState::Running);
        assert_eq!(job(&v, b).state, TransferState::Queued);
        v.set_active_folder(Some(id(2))).unwrap();
        for reply in held {
            reply.send(()).unwrap();
        }
        let (_, reply) = events.recv_timeout(TEN).unwrap();
        let a_state = job(&v, a);
        let b_state = job(&v, b).state;
        gate.disarm();
        reply.send(()).unwrap();
        assert_eq!(worker.join().unwrap().unwrap(), 1);
        assert_eq!(
            (a_state.state, a_state.bytes_done),
            (TransferState::Queued, (4 * CS) as u64)
        );
        assert_eq!(b_state, TransferState::Running);
    });
    assert_eq!(job(&v, b).state, TransferState::Done);
    assert_eq!(fs::read(out.join("b/b.bin")).unwrap(), b"b");
    assert!(!out.join("a.bin").exists());
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 5);

    v.set_active_folder(None).unwrap();
    v.clear_cache().unwrap();
    assert_eq!(run(&v, 1).unwrap(), 1);
    assert_eq!(
        f.remote.call_count(CallKind::GetBlob),
        7,
        "prefix was not refetched"
    );
    assert_eq!(fs::read(out.join("a.bin")).unwrap(), big);
}

/// Selection used to walk the whole focused subtree for every job picked; it
/// now reads jobs in creation order and checks each ancestry (the store unit
/// test bounds that cost). Order through the driver is unchanged: root and no
/// focus are one tier, oldest first; a folder focus runs the oldest job inside
/// its subtree, down to a file below it, before an older one outside.
#[test]
fn root_focus_runs_the_oldest_and_a_folder_focus_runs_its_subtree_first() {
    let (f, v) = Fixture::configured();
    f.append(vec![
        dir(1, 0, "a"),
        dir(2, 1, "nested"),
        dir(3, 0, "b"),
        file(10, 2, "deep.bin", f.info(b"deep", None)),
        file(11, 1, "direct.bin", f.info(b"direct", None)),
        file(12, 3, "other.bin", f.info(b"other", None)),
    ]);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    let out_s = out.to_str().unwrap().to_owned();
    let states = |ids: &[u64]| ids.iter().map(|id| job(&v, *id).state).collect::<Vec<_>>();
    // Oldest first: other.bin in b, then deep.bin in a/nested.
    let other = v
        .export_enqueue_file(text(12), out_s.clone(), None)
        .unwrap();
    let deep = v
        .export_enqueue_file(text(10), out_s.clone(), None)
        .unwrap();
    assert_eq!(
        v.active_folder().unwrap(),
        None,
        "a session opens unfocused"
    );
    assert_eq!(run(&v, 1).unwrap(), 1);
    assert_eq!(
        states(&[other, deep]),
        [TransferState::Done, TransferState::Queued]
    );
    // Three more jobs, oldest first: b/other.bin, then two inside a/nested and a.
    let again = v
        .export_enqueue_file(text(12), out_s.clone(), Some("again.bin".into()))
        .unwrap();
    let deeper = v
        .export_enqueue_file(text(10), out_s.clone(), Some("deeper.bin".into()))
        .unwrap();
    let direct = v
        .export_enqueue_file(text(11), out_s.clone(), Some("direct.bin".into()))
        .unwrap();
    // Root focus is one tier as well: the oldest of the four runs.
    v.set_active_folder(Some(id(0))).unwrap();
    assert_eq!(run(&v, 1).unwrap(), 1);
    assert_eq!(
        states(&[deep, again, deeper, direct]),
        [
            TransferState::Done,
            TransferState::Queued,
            TransferState::Queued,
            TransferState::Queued
        ]
    );
    // A file two levels down the focus outranks the older job in b.
    v.set_active_folder(Some(id(2))).unwrap();
    assert_eq!(run(&v, 1).unwrap(), 1);
    assert_eq!(
        states(&[again, deeper, direct]),
        [
            TransferState::Queued,
            TransferState::Done,
            TransferState::Queued
        ]
    );
    // A file directly in the focus outranks it too.
    v.set_active_folder(Some(id(1))).unwrap();
    assert_eq!(run(&v, 1).unwrap(), 1);
    assert_eq!(
        states(&[again, direct]),
        [TransferState::Queued, TransferState::Done]
    );
    // The last job sits in b, which is the focus now.
    v.set_active_folder(Some(id(3))).unwrap();
    assert_eq!(run(&v, 1).unwrap(), 1);
    assert_eq!(states(&[again]), [TransferState::Done]);
    for (name, bytes) in [
        ("other.bin", &b"other"[..]),
        ("deep.bin", &b"deep"[..]),
        ("again.bin", &b"other"[..]),
        ("deeper.bin", &b"deep"[..]),
        ("direct.bin", &b"direct"[..]),
    ] {
        assert_eq!(fs::read(out.join(name)).unwrap(), bytes, "{name}");
    }
    assert_eq!(fs::read_dir(&out).unwrap().count(), 5);
}

#[test]
fn tree_export_publishes_empty_directories_across_pages() {
    let (f, v) = Fixture::configured();
    let mut ops = vec![dir(1, 0, "tree"), dir(2, 1, "empty")];
    ops.extend((3..43).map(|n| dir(n, 2, &format!("child-{n}"))));
    f.append(ops);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    let job_id = v
        .export_enqueue_tree(text(1), out.to_str().unwrap().into(), None)
        .unwrap();
    assert_eq!(run(&v, 1).unwrap(), 1);
    assert_eq!(job(&v, job_id).state, TransferState::Done);
    let empty = out.join("tree/empty");
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 40);
    assert!((3..43).all(|n| empty.join(format!("child-{n}")).is_dir()));
}

#[test]
fn a_tampered_staging_prefix_restarts_its_entry_instead_of_trusting_it() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = configured(&f, gate.remote(f.remote.clone()));
    let big = large(5, 3);
    f.append(vec![file(10, 0, "big.bin", info_w(&f, &big))]);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    let id = v
        .export_enqueue_file(text(10), out.to_str().unwrap().into(), None)
        .unwrap();
    let cancel = CancelToken::new();
    let events = gate.arm(&[CallKind::GetBlob]);
    let first = thread::scope(|s| {
        let worker = s.spawn(|| v.export_run_queue(10, &Log::default(), &cancel));
        for _ in 0..4 {
            events.recv_timeout(TEN).unwrap().1.send(()).unwrap();
        }
        let held: Vec<_> = (0..2)
            .map(|_| events.recv_timeout(TEN).unwrap().1)
            .collect();
        cancel.cancel();
        gate.disarm();
        for h in held {
            h.send(()).unwrap();
        }
        worker.join().unwrap()
    });
    assert_eq!(first, Err(SsyncError::Cancelled));
    let part = fs::read_dir(&out).unwrap().next().unwrap().unwrap().path();
    assert_eq!(fs::metadata(&part).unwrap().len(), (4 * W) as u64);
    assert_eq!(job(&v, id).bytes_done, (4 * W) as u64);
    // Flip one staged byte: the journaled prefix no longer matches.
    let mut bytes = fs::read(&part).unwrap();
    bytes[10] ^= 0xff;
    fs::write(&part, &bytes).unwrap();
    v.clear_cache().unwrap();
    assert_eq!(run(&v, 10).unwrap(), 1);
    assert_eq!(
        f.remote.call_count(CallKind::GetBlob),
        12,
        "every chunk fetched again"
    );
    assert_eq!(fs::read(out.join("big.bin")).unwrap(), big);
    assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
    assert_eq!(job(&v, id).state, TransferState::Done);
}

#[test]
fn a_replaced_destination_directory_fails_the_job_before_writing_anything() {
    let (f, v) = Fixture::configured();
    let plain = b"pinned".to_vec();
    f.append(vec![file(10, 0, "p.txt", f.info(&plain, None))]);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    let id = v
        .export_enqueue_file(text(10), out.to_str().unwrap().into(), None)
        .unwrap();
    fs::rename(&out, f.tmp.path().join("old")).unwrap();
    fs::create_dir(&out).unwrap();
    assert_eq!(run(&v, 10).unwrap(), 0);
    let j = job(&v, id);
    assert_eq!(j.state, TransferState::Failed);
    assert!(
        j.error.as_deref().unwrap().contains("destination changed"),
        "{j:?}"
    );
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 0);
    // Restoring the original directory lets a resume finish.
    fs::remove_dir(&out).unwrap();
    fs::rename(f.tmp.path().join("old"), &out).unwrap();
    v.export_resume(id).unwrap();
    assert_eq!(run(&v, 10).unwrap(), 1);
    assert_eq!(fs::read(out.join("p.txt")).unwrap(), plain);
}

#[test]
fn remove_drops_a_staging_prefix_cancel_keeps_it_and_drivers_exclude_each_other() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = configured(&f, gate.remote(f.remote.clone()));
    let big = large(5, 5);
    f.append(vec![file(10, 0, "big.bin", info_w(&f, &big))]);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    let a = v
        .export_enqueue_file(
            text(10),
            out.to_str().unwrap().into(),
            Some("one.bin".into()),
        )
        .unwrap();
    let b = v
        .export_enqueue_file(
            text(10),
            out.to_str().unwrap().into(),
            Some("two.bin".into()),
        )
        .unwrap();
    let c = v
        .export_enqueue_file(
            text(10),
            out.to_str().unwrap().into(),
            Some("three.bin".into()),
        )
        .unwrap();
    assert!(matches!(
        v.export_enqueue_tree(text(10), out.to_str().unwrap().into(), None),
        Err(SsyncError::InvalidArgument(_))
    ));
    // While a driver holds a reply, administration is refused.
    let cancel = CancelToken::new();
    let events = gate.arm(&[CallKind::GetBlob]);
    thread::scope(|s| {
        let worker = s.spawn(|| v.export_run_queue(2, &Log::default(), &cancel));
        for _ in 0..4 {
            events.recv_timeout(TEN).unwrap().1.send(()).unwrap();
        }
        let held: Vec<_> = (0..2)
            .map(|_| events.recv_timeout(TEN).unwrap().1)
            .collect();
        assert!(matches!(run(&v, 1), Err(SsyncError::Conflict(_))));
        assert!(matches!(v.export_cancel(a), Err(SsyncError::Conflict(_))));
        assert!(matches!(v.export_remove(a), Err(SsyncError::Conflict(_))));
        cancel.cancel();
        gate.disarm();
        for h in held {
            h.send(()).unwrap();
        }
        assert_eq!(worker.join().unwrap(), Err(SsyncError::Cancelled));
    });
    let part = fs::read_dir(&out).unwrap().next().unwrap().unwrap().path();
    assert!(
        part.file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".part")
    );
    // Remove forgets a, b and c: the staging prefix goes with a.
    v.export_remove(b).unwrap();
    assert!(
        fs::read_dir(&out)
            .unwrap()
            .any(|e| e.unwrap().path() == part)
    );
    v.export_remove(a).unwrap();
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
    assert_eq!(v.export_list(0, 10).unwrap().len(), 1);
    // Cancel keeps c's journal; resume runs it; max_jobs bounds a call.
    v.export_cancel(c).unwrap();
    assert_eq!(job(&v, c).state, TransferState::Cancelled);
    assert_eq!(run(&v, 10).unwrap(), 0);
    v.export_resume(c).unwrap();
    let d = v
        .export_enqueue_file(
            text(10),
            out.to_str().unwrap().into(),
            Some("four.bin".into()),
        )
        .unwrap();
    assert_eq!(
        v.export_run_queue(1, &Log::default(), &CancelToken::new())
            .unwrap(),
        1
    );
    assert_eq!(job(&v, c).state, TransferState::Done);
    assert_eq!(job(&v, d).state, TransferState::Queued);
    assert_eq!(run(&v, 10).unwrap(), 1);
    assert_eq!(fs::read(out.join("three.bin")).unwrap(), big);
    assert_eq!(fs::read(out.join("four.bin")).unwrap(), big);
    assert!(matches!(
        v.export_run_queue(0, &Log::default(), &CancelToken::new()),
        Err(SsyncError::InvalidArgument(_))
    ));
}

#[test]
fn policy_blocks_before_any_fetch_and_lock_retires_every_export_call() {
    let (f, v) = Fixture::configured();
    let plain = b"policy".to_vec();
    f.append(vec![
        dir(1, 0, "d"),
        file(10, 1, "p.txt", f.info(&plain, None)),
    ]);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    let file_job = v
        .export_enqueue_file(text(10), out.to_str().unwrap().into(), None)
        .unwrap();
    let tree_job = v
        .export_enqueue_tree(text(1), out.to_str().unwrap().into(), None)
        .unwrap();
    v.set_transfer_policy(TransferPolicy {
        paused: true,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(run(&v, 5), Err(SsyncError::PolicyBlocked));
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 0);
    assert_eq!(job(&v, file_job).state, TransferState::Queued);
    assert_eq!(job(&v, file_job).bytes_done, 0);
    // A policy block on the second job leaves the first one settled.
    v.set_transfer_policy(TransferPolicy::default()).unwrap();
    assert_eq!(run(&v, 5).unwrap(), 2);
    assert_eq!(fs::read(out.join("p.txt")).unwrap(), plain);
    assert_eq!(fs::read(out.join("d").join("p.txt")).unwrap(), plain);
    // Everything needs an unlocked session; rows survive lock.
    let key = v.export_session_key().unwrap();
    v.lock().unwrap();
    assert_eq!(v.export_list(0, 1), Err(SsyncError::Locked));
    assert!(
        v.export_enqueue_file(text(10), out.to_str().unwrap().into(), None)
            .is_err()
    );
    assert_eq!(run(&v, 1), Err(SsyncError::Locked));
    v.unlock_with_session_key(key).unwrap();
    let jobs = v.export_list(0, 10).unwrap();
    assert_eq!(
        jobs.iter().map(|j| j.id).collect::<Vec<_>>(),
        [tree_job, file_job]
    );
    assert!(jobs.iter().all(|j| j.state == TransferState::Done));
}

/// Holds the first armed blob GET until its run's transport interrupt fires
/// (as an HTTP disposable pool would shut the socket) or the test releases it.
#[derive(Default)]
struct HeldShared {
    armed: Mutex<Option<std::sync::mpsc::Sender<bool>>>,
    release: std::sync::atomic::AtomicBool,
    interrupted: std::sync::atomic::AtomicBool,
    /// End a released (non-interrupted) GET as a `Network` failure instead of
    /// completing it.
    fail_when_released: std::sync::atomic::AtomicBool,
    /// Keep the GET held through a transport interrupt (a lock's socket
    /// shutdown) so a test can land the lock fully before the GET ends.
    hold_through_interrupt: std::sync::atomic::AtomicBool,
}
#[derive(Clone)]
struct Held {
    inner: ssync_net::MemoryRemote,
    stop: Option<std::sync::Arc<ssync_net::TransportInterrupt>>,
    shared: std::sync::Arc<HeldShared>,
}
impl Remote for Held {
    fn disposable(
        &self,
        stop: std::sync::Arc<ssync_net::TransportInterrupt>,
    ) -> Option<std::sync::Arc<dyn Remote>> {
        Some(std::sync::Arc::new(Held {
            stop: Some(stop),
            ..self.clone()
        }))
    }
    fn get_blob(&self, id: &ssync_net::BlobId) -> ssync_net::RemoteResult<Vec<u8>> {
        use std::sync::atomic::Ordering::SeqCst;
        let Some(reached) = self.shared.armed.lock().unwrap().take() else {
            return self.inner.get_blob(id);
        };
        reached.send(self.stop.is_some()).unwrap();
        let end = std::time::Instant::now() + TEN;
        loop {
            let interrupted = self.stop.as_ref().is_some_and(|s| s.is_interrupted());
            if interrupted && !self.shared.hold_through_interrupt.load(SeqCst) {
                self.shared.interrupted.store(true, SeqCst);
                return Err(ssync_net::RemoteError::Network(
                    "connection shut down".into(),
                ));
            }
            if self.shared.release.load(SeqCst) {
                // `release` is stored only after `cancel()` returned, so re-checking the
                // interrupt here is deterministic: the GET still ends as interrupted.
                if self.stop.as_ref().is_some_and(|s| s.is_interrupted()) {
                    self.shared.interrupted.store(true, SeqCst);
                    return Err(ssync_net::RemoteError::Network(
                        "connection shut down".into(),
                    ));
                }
                if self.shared.fail_when_released.load(SeqCst) {
                    return Err(ssync_net::RemoteError::Network("connection reset".into()));
                }
                return self.inner.get_blob(id);
            }
            assert!(std::time::Instant::now() < end, "held GET never ended");
            thread::yield_now();
        }
    }
    fn stats(&self) -> ssync_net::RemoteResult<ssync_net::ServerStats> {
        self.inner.stats()
    }
    fn put_blob(
        &self,
        id: &ssync_net::BlobId,
        b: &[u8],
    ) -> ssync_net::RemoteResult<ssync_net::PutOutcome> {
        self.inner.put_blob(id, b)
    }
    fn has_blob(&self, id: &ssync_net::BlobId) -> ssync_net::RemoteResult<bool> {
        self.inner.has_blob(id)
    }
    fn missing_blobs(
        &self,
        ids: &[ssync_net::BlobId],
    ) -> ssync_net::RemoteResult<Vec<ssync_net::BlobId>> {
        self.inner.missing_blobs(ids)
    }
    fn get_vault(&self) -> ssync_net::RemoteResult<Option<ssync_net::VaultHeader>> {
        self.inner.get_vault()
    }
    fn create_vault(&self, b: &[u8]) -> ssync_net::RemoteResult<()> {
        self.inner.create_vault(b)
    }
    fn replace_vault(&self, b: &[u8], tag: &str) -> ssync_net::RemoteResult<()> {
        self.inner.replace_vault(b, tag)
    }
    fn append_log(
        &self,
        id: &ssync_net::RecordId,
        b: &[u8],
        head: Option<u64>,
    ) -> ssync_net::RemoteResult<u64> {
        self.inner.append_log(id, b, head)
    }
    fn read_log(
        &self,
        after: u64,
        limit: u32,
        max: u64,
    ) -> ssync_net::RemoteResult<ssync_net::LogPage> {
        self.inner.read_log(after, limit, max)
    }
    fn log_head(&self) -> ssync_net::RemoteResult<u64> {
        self.inner.log_head()
    }
    fn wait_log(&self, after: u64, timeout: u32) -> ssync_net::RemoteResult<u64> {
        self.inner.wait_log(after, timeout)
    }
}

/// `run_exports` registers its transport interrupt with the cancel token and
/// lock; an in-flight blob GET must be sent on that transport so cancelling
/// interrupts it instead of waiting for the reply.
#[test]
fn cancel_interrupts_an_in_flight_export_blob_get() {
    use std::sync::atomic::Ordering::SeqCst;
    let f = Fixture::new();
    let held = Held {
        inner: f.remote.clone(),
        stop: None,
        shared: Default::default(),
    };
    let shared = held.shared.clone();
    let v = configured(&f, held);
    let plain = b"held".to_vec();
    f.append(vec![file(10, 0, "h.txt", f.info(&plain, None))]);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    let job_id = v
        .export_enqueue_file(text(10), out.to_str().unwrap().into(), None)
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    *shared.armed.lock().unwrap() = Some(tx);
    let cancel = CancelToken::new();
    let (bound, result) = thread::scope(|s| {
        let worker = s.spawn(|| v.export_run_queue(1, &Log::default(), &cancel));
        let bound = rx.recv_timeout(TEN);
        cancel.cancel();
        // Bounded cleanup: a GET that missed the interrupt still ends.
        shared.release.store(true, SeqCst);
        (bound, worker.join().unwrap())
    });
    assert_eq!(bound, Ok(true), "export GET bypassed the run's transport");
    assert!(shared.interrupted.load(SeqCst));
    assert_eq!(result, Err(SsyncError::Cancelled));
    assert_eq!(job(&v, job_id).state, TransferState::Queued);
    assert!(!out.join("h.txt").exists());
}

/// A held GET that fails as `Network` with no cancellation keeps its class
/// through the driver's reclassification (review S2): only a cancelled run
/// reports `Cancelled`.
#[test]
fn held_get_network_without_cancel_keeps_network() {
    use std::sync::atomic::Ordering::SeqCst;
    let f = Fixture::new();
    let held = Held {
        inner: f.remote.clone(),
        stop: None,
        shared: Default::default(),
    };
    let shared = held.shared.clone();
    shared.fail_when_released.store(true, SeqCst);
    let v = configured(&f, held);
    let plain = b"held".to_vec();
    f.append(vec![file(10, 0, "h.txt", f.info(&plain, None))]);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    let job_id = v
        .export_enqueue_file(text(10), out.to_str().unwrap().into(), None)
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    *shared.armed.lock().unwrap() = Some(tx);
    let (bound, result) = thread::scope(|s| {
        let worker = s.spawn(|| v.export_run_queue(1, &Log::default(), &CancelToken::new()));
        let bound = rx.recv_timeout(TEN);
        // Bounded cleanup: end the held GET without cancelling anything.
        shared.release.store(true, SeqCst);
        (bound, worker.join().unwrap())
    });
    assert_eq!(bound, Ok(true), "export GET bypassed the run's transport");
    assert!(!shared.interrupted.load(SeqCst));
    assert_eq!(result, Err(SsyncError::Network("connection reset".into())));
    assert_eq!(job(&v, job_id).state, TransferState::Queued);
    assert!(!out.join("h.txt").exists());
}

/// A lock landing while a GET is held rides out the run's socket interrupt and
/// still reports `Locked`, not `Cancelled`: only the cancel token reclassifies
/// (review S2).
#[test]
fn held_get_lock_without_cancel_keeps_locked() {
    use std::sync::atomic::Ordering::SeqCst;
    let f = Fixture::new();
    let held = Held {
        inner: f.remote.clone(),
        stop: None,
        shared: Default::default(),
    };
    let shared = held.shared.clone();
    shared.hold_through_interrupt.store(true, SeqCst);
    let v = configured(&f, held);
    let plain = b"held".to_vec();
    f.append(vec![file(10, 0, "h.txt", f.info(&plain, None))]);
    v.sync_now().unwrap();
    let out = dest(&f, "out");
    v.export_enqueue_file(text(10), out.to_str().unwrap().into(), None)
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    *shared.armed.lock().unwrap() = Some(tx);
    let (bound, result) = thread::scope(|s| {
        let worker = s.spawn(|| v.export_run_queue(1, &Log::default(), &CancelToken::new()));
        let bound = rx.recv_timeout(TEN);
        // The lock's interrupt is ridden out by the held GET, so the lock has
        // fully landed (session gone) before the GET can end.
        v.lock().unwrap();
        // Bounded cleanup: end the held GET only after the lock has landed.
        shared.release.store(true, SeqCst);
        (bound, worker.join().unwrap())
    });
    assert_eq!(bound, Ok(true), "export GET bypassed the run's transport");
    assert!(shared.interrupted.load(SeqCst));
    assert_eq!(result, Err(SsyncError::Locked));
    assert!(!out.join("h.txt").exists());
}
