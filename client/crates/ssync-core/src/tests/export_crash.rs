//! Durable export failure points. A child process (this test binary,
//! re-executed) runs the export driver and calls `process::exit` at one named
//! point: no destructors, no lock, no requeue. The parent then reopens the vault
//! and checks that a restart reconciles to exactly one complete output without
//! refetching, without a second copy and without touching anything it does not
//! own.
use super::*;
use ssync_format::{FileKey, record::FileInfo};
use ssync_net::{CallKind, HttpRemote};
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::os::unix::fs::MetadataExt;
use std::process::Command;

pub(super) const CUT: &str = "SSYNC_TEST_EXPORT_CUT";
pub(super) const EXIT: i32 = 86;
const DIR: &str = "SSYNC_TEST_EXPORT_DIR";
const KEY: &str = "SSYNC_TEST_EXPORT_KEY";
const URL: &str = "SSYNC_TEST_EXPORT_URL";
const CS: u32 = ssync_format::blob::MIN_CHUNK_SIZE;

struct Quiet;
impl TransferProgress for Quiet {
    fn on_progress(&self, _: u64, _: u64) {}
}

fn open(path: &Path, url: &str) -> Vault {
    let p = path.display().to_string();
    let remote = HttpRemote::new(url, TEST_TOKEN).unwrap();
    Vault::open_with_remote(p.clone(), p, Box::new(remote)).unwrap()
}

/// Runs inside the re-executed child only.
#[test]
#[ignore = "child process of the export failure-point tests"]
fn child() {
    let Ok(dir) = std::env::var(DIR) else {
        return;
    };
    let v = open(Path::new(&dir), &std::env::var(URL).unwrap());
    v.unlock_with_session_key(hex::decode(std::env::var(KEY).unwrap()).unwrap())
        .unwrap();
    let r = v.export_run_queue(10, &Quiet, &CancelToken::new());
    // The named failure point was not reached.
    eprintln!("export child finished without its cut: {r:?}");
    std::process::exit(3);
}

struct Case {
    tmp: tempfile::TempDir,
    server: TestServer,
    key: Vec<u8>,
    out: PathBuf,
}
const A: &[u8] = b"alpha bytes";
const B: &[u8] = b"bravo, nested";
const NOTE: &[u8] = b"a single file";
/// album/ { a.txt, sub/ { b.txt }, empty/ } and note.txt at the root.
const ALBUM: u8 = 1;
const NOTE_ID: u8 = 5;

impl Case {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let remote = MemoryRemote::new();
        let (header, _, recovery) = VaultHeader::create("pw").unwrap();
        remote.create_vault(&header.to_json().unwrap()).unwrap();
        let server = TestServer::with_store(TEST_TOKEN, remote.clone()).unwrap();
        let data = tmp.path().join("vault");
        fs::create_dir(&data).unwrap();
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        let v = open(&data, server.url());
        v.configure(server.url().into(), TEST_TOKEN.into(), "dev".into())
            .unwrap();
        v.unlock_with_recovery_key(recovery.to_text().to_string())
            .unwrap();
        let id = |n: u8| {
            let mut id = [0u8; 16];
            id[15] = n;
            id
        };
        let dir = |n: u8, parent: [u8; 16], name: &str| {
            Op::put(PutNode {
                id: id(n).to_vec(),
                parent_id: parent.to_vec(),
                kind: 1,
                name: name.into(),
                ..Default::default()
            })
        };
        let file = |n: u8, parent: [u8; 16], name: &str, plain: &[u8]| {
            let fk = FileKey::generate().unwrap();
            let sealed = ssync_format::seal_chunk(&fk, 0, plain.len() as u64, CS, plain).unwrap();
            let blob = ssync_format::blob_id(&sealed);
            remote.put_blob(&blob, &sealed).unwrap();
            Op::put(PutNode {
                id: id(n).to_vec(),
                parent_id: parent.to_vec(),
                kind: 2,
                name: name.into(),
                file: Some(FileInfo {
                    format_version: 0,
                    key_slots: Vec::new(),
                    chunk_key_slots: Vec::new(),
                    size: plain.len() as u64,
                    chunk_size: CS,
                    chunk_ids: blob.to_vec(),
                    file_key: fk.as_bytes().to_vec(),
                    content_hash: ssync_format::content_hash(plain).to_vec(),
                    media: None,
                    thumb: None,
                 chunk_lengths: Vec::new() }),
                ..Default::default()
            })
        };
        let root = [0u8; 16];
        let ops = vec![
            dir(ALBUM, root, "album"),
            dir(2, id(ALBUM), "sub"),
            dir(3, id(ALBUM), "empty"),
            file(4, id(ALBUM), "a.txt", A),
            file(6, id(2), "b.txt", B),
            file(NOTE_ID, root, "note.txt", NOTE),
        ];
        let rid = random_id().unwrap();
        let record = LogRecord {
            device_id: rid.to_vec(),
            device_counter: 1,
            ops,
            ..Default::default()
        };
        let master = header.open_with_recovery_key(&recovery).unwrap();
        remote
            .append_log(
                &rid,
                &seal_record(&master.log_key(), header.vault_id(), &rid, &record).unwrap(),
                None,
            )
            .unwrap();
        v.sync_now().unwrap();
        let key = v.export_session_key().unwrap();
        Self {
            tmp,
            server,
            key,
            out,
        }
    }
    fn data(&self) -> PathBuf {
        self.tmp.path().join("vault")
    }
    fn vault(&self) -> Vault {
        let v = open(&self.data(), self.server.url());
        v.unlock_with_session_key(self.key.clone()).unwrap();
        v
    }
    fn node(n: u8) -> String {
        format!("{:032x}", n)
    }
    fn fetches(&self) -> usize {
        let s = self.server.store();
        s.call_count(CallKind::GetBlob) + s.call_count(CallKind::BatchFetch)
    }
    /// Runs the queue in a child that exits at `point`.
    fn crash_at(&self, point: &str) {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["tests::export_crash::child", "--exact", "--ignored"])
            .env(DIR, self.data())
            .env(KEY, hex::encode(&self.key))
            .env(URL, self.server.url())
            .env(CUT, point)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(EXIT), "cut {point} was not reached");
    }
    fn names(&self) -> Vec<String> {
        let mut n: Vec<_> = fs::read_dir(&self.out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        n.sort();
        n
    }
    fn raw(&self, sql: &str, job: u64) -> i64 {
        let master = MasterKey::from_bytes(self.key.as_slice().try_into().unwrap());
        let db = open_store_read_only(&self.data(), &master.local_key()).unwrap();
        db.query_row(sql, [job as i64], |r| r.get(0)).unwrap()
    }
    /// The job's journaled staging name.
    fn staging(&self, job: u64) -> String {
        let master = MasterKey::from_bytes(self.key.as_slice().try_into().unwrap());
        let db = open_store_read_only(&self.data(), &master.local_key()).unwrap();
        db.query_row("SELECT staging FROM export_jobs WHERE id=?1", [job], |r| {
            r.get(0)
        })
        .unwrap()
    }
    fn job_state(&self, job: u64) -> (i64, i64) {
        (
            self.raw("SELECT state FROM export_jobs WHERE id=?1", job),
            self.raw("SELECT published FROM export_jobs WHERE id=?1", job),
        )
    }
    fn assert_album(&self, name: &str) {
        let root = self.out.join(name);
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), A);
        assert_eq!(fs::read(root.join("sub/b.txt")).unwrap(), B);
        assert!(root.join("empty").is_dir());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 3);
    }
    fn enqueue_tree(&self) -> u64 {
        let v = self.vault();
        let id = v
            .export_enqueue_tree(Self::node(ALBUM), self.out.display().to_string(), None)
            .unwrap();
        v.lock().unwrap();
        id
    }
}

fn state(v: &Vault, id: u64) -> ExportJob {
    v.export_list(0, 100)
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .unwrap()
}

/// The reported window: crash after the tree's no-replace rename, before the
/// journal says `Done`. The restart adopts the renamed root by its pinned
/// identity: `Done`, no refetch, no second copy, the same inodes.
#[test]
fn crash_after_tree_rename_before_done_reconciles_to_the_published_tree() {
    let c = Case::new();
    let job = c.enqueue_tree();
    c.crash_at("tree-renamed");
    assert_eq!(c.names(), ["album"], "renamed, staging gone");
    // The job is not `Done` while its rename is unjournaled.
    assert_eq!(c.job_state(job), (1, 0));
    let ino = fs::metadata(c.out.join("album/a.txt")).unwrap().ino();
    let fetched = c.fetches();
    let v = c.vault();
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(1));
    let j = state(&v, job);
    assert_eq!(
        (j.state, j.files_done, j.files_failed),
        (TransferState::Done, 2, 0)
    );
    assert_eq!(c.job_state(job), (2, 1));
    assert_eq!(c.fetches(), fetched, "nothing refetched");
    assert_eq!(c.names(), ["album"]);
    c.assert_album("album");
    assert_eq!(fs::metadata(c.out.join("album/a.txt")).unwrap().ino(), ino);
    // Idempotent: another run and a remove leave the output alone.
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(0));
    v.export_remove(job).unwrap();
    c.assert_album("album");
}

/// Crash after every entry is complete, before the rename: the job is still
/// unfinished (not `Done`) and a restart only renames.
#[test]
fn crash_after_settle_before_rename_publishes_on_restart_without_refetch() {
    let c = Case::new();
    let job = c.enqueue_tree();
    c.crash_at("tree-settled");
    assert_eq!(c.job_state(job), (1, 0));
    let names = c.names();
    assert_eq!(names.len(), 1);
    assert!(names[0].starts_with(".ssync-export-"), "{names:?}");
    let fetched = c.fetches();
    let v = c.vault();
    assert_eq!(state(&v, job).state, TransferState::Running);
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(1));
    assert_eq!(c.job_state(job), (2, 1));
    assert_eq!(c.fetches(), fetched);
    assert_eq!(c.names(), ["album"]);
    c.assert_album("album");
}

/// The same window, but the user created `album` before the restart: it is
/// never replaced or merged into. The job fails, the user's data and the
/// staged tree both stay, and a resume after the user frees the name finishes.
#[test]
fn a_name_taken_during_the_crash_window_is_never_overwritten() {
    let c = Case::new();
    let job = c.enqueue_tree();
    c.crash_at("tree-settled");
    fs::create_dir(c.out.join("album")).unwrap();
    fs::write(c.out.join("album/mine.txt"), b"user data").unwrap();
    let v = c.vault();
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(0));
    let j = state(&v, job);
    assert_eq!(j.state, TransferState::Failed);
    assert!(
        j.error.as_deref().unwrap().contains("already exists"),
        "{j:?}"
    );
    assert_eq!(
        fs::read(c.out.join("album/mine.txt")).unwrap(),
        b"user data"
    );
    assert_eq!(fs::read_dir(c.out.join("album")).unwrap().count(), 1);
    assert_eq!(c.names().len(), 2, "staged tree kept for resume");
    let fetched = c.fetches();
    fs::rename(c.out.join("album"), c.tmp.path().join("kept")).unwrap();
    v.export_resume(job).unwrap();
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(1));
    assert_eq!(c.fetches(), fetched);
    assert_eq!(c.names(), ["album"]);
    c.assert_album("album");
    assert_eq!(
        fs::read(c.tmp.path().join("kept/mine.txt")).unwrap(),
        b"user data"
    );
}

/// An older build wrote `Done` before the rename. A store left in that state
/// (`Done`, unpublished) must still be finished, in both crash images.
#[test]
fn a_legacy_done_but_unpublished_tree_is_reconciled() {
    for point in ["tree-settled", "tree-renamed"] {
        let c = Case::new();
        let job = c.enqueue_tree();
        c.crash_at(point);
        let master = MasterKey::from_bytes(c.key.as_slice().try_into().unwrap());
        let db = open_encrypted(
            &fs::canonicalize(c.data()).unwrap().join(STORE),
            &master.local_key(),
            OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .unwrap()
        .unwrap();
        db.execute("UPDATE export_jobs SET state=2 WHERE id=?1", [job as i64])
            .unwrap();
        drop(db);
        let fetched = c.fetches();
        let v = c.vault();
        assert_eq!(
            v.export_run_queue(10, &Quiet, &CancelToken::new()),
            Ok(1),
            "{point}"
        );
        assert_eq!(c.job_state(job), (2, 1), "{point}");
        assert_eq!(c.fetches(), fetched, "{point}");
        assert_eq!(c.names(), ["album"], "{point}");
        c.assert_album("album");
    }
}

/// Crash right after the staging root's `mkdir`, before its identity is
/// journaled. The restart cannot tell that root from anyone else's folder under
/// the same name, so, like an unowned staged file, it is left alone: the job
/// takes a fresh staging name and finishes. The empty root from the crash stays
/// behind, and even a remove never touches it.
#[test]
fn crash_after_root_mkdir_leaves_the_unpinned_root_alone_and_takes_a_fresh_one() {
    let c = Case::new();
    let job = c.enqueue_tree();
    c.crash_at("root-made");
    let names = c.names();
    assert_eq!(names.len(), 1);
    assert!(names[0].starts_with(".ssync-export-"), "{names:?}");
    let orphan = names[0].clone();
    assert_eq!(c.staging(job), orphan, "the journal still names the orphan");
    let v = c.vault();
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(1));
    assert_eq!(c.job_state(job), (2, 1));
    assert_ne!(c.staging(job), orphan, "the journal moved to a fresh name");
    assert_eq!(c.names(), [orphan.clone(), "album".to_string()]);
    c.assert_album("album");
    assert_eq!(fs::read_dir(c.out.join(&orphan)).unwrap().count(), 0);
    v.export_remove(job).unwrap();
    assert_eq!(
        fs::read_dir(c.out.join(&orphan)).unwrap().count(),
        0,
        "not this job's root: left alone"
    );
    c.assert_album("album");
}

/// A staging name without a journaled identity may be occupied by someone
/// else's object: the tag is random, but a name is no proof of ownership. It is
/// never adopted: nothing is written into it, it is not published under the
/// job's name and a remove does not delete its contents. The job takes a fresh
/// name, whether the object is a folder or a file.
#[test]
fn an_unpinned_staging_name_held_by_someone_else_is_never_adopted() {
    // A folder with user data.
    let c = Case::new();
    let job = c.enqueue_tree();
    let staging = c.staging(job);
    let theirs = c.out.join(&staging);
    fs::create_dir(&theirs).unwrap();
    fs::write(theirs.join("mine.txt"), b"user data").unwrap();
    let v = c.vault();
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(1));
    let j = state(&v, job);
    assert_eq!(
        (j.state, j.files_done, j.files_failed),
        (TransferState::Done, 2, 0),
        "{j:?}"
    );
    assert_ne!(c.staging(job), staging, "published from a fresh root");
    c.assert_album("album");
    assert_eq!(fs::read(theirs.join("mine.txt")).unwrap(), b"user data");
    assert_eq!(
        fs::read_dir(&theirs).unwrap().count(),
        1,
        "nothing written in"
    );
    v.export_remove(job).unwrap();
    assert_eq!(
        fs::read(theirs.join("mine.txt")).unwrap(),
        b"user data",
        "a remove deletes only the job's own root"
    );
    assert_eq!(fs::read_dir(&theirs).unwrap().count(), 1);
    c.assert_album("album");
    drop(v);

    // When a run was interrupted after the first file was staged, the adopted
    // folder used to be removed together with the job. Only the job's own fresh
    // root is pinned now: a remove takes that one and leaves the foreign folder
    // as it was.
    let c = Case::new();
    let job = c.enqueue_tree();
    let staging = c.staging(job);
    let theirs = c.out.join(&staging);
    fs::create_dir(&theirs).unwrap();
    fs::write(theirs.join("mine.txt"), b"user data").unwrap();
    c.crash_at("entry-staged");
    let fresh = c.staging(job);
    assert_ne!(fresh, staging);
    assert_eq!(fs::read_dir(c.out.join(&fresh)).unwrap().count(), 1);
    assert_eq!(
        fs::read_dir(&theirs).unwrap().count(),
        1,
        "nothing written in"
    );
    let v = c.vault();
    v.export_remove(job).unwrap();
    assert_eq!(c.names(), [staging.as_str()]);
    assert_eq!(fs::read(theirs.join("mine.txt")).unwrap(), b"user data");
    assert_eq!(fs::read_dir(&theirs).unwrap().count(), 1);

    // A file: the job is not stuck either.
    let c = Case::new();
    let job = c.enqueue_tree();
    let staging = c.staging(job);
    fs::write(c.out.join(&staging), b"user data").unwrap();
    let v = c.vault();
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(1));
    assert_eq!(c.job_state(job), (2, 1));
    assert_ne!(c.staging(job), staging);
    c.assert_album("album");
    assert_eq!(fs::read(c.out.join(&staging)).unwrap(), b"user data");
    assert_eq!(c.names().len(), 2);
}

/// Crash after an entry's verified rename, before the entry is journaled
/// complete. The output carries the staged inode, so the restart recognizes
/// it under its name or, when the name was already taken by the user, under
/// its alternate. Nothing is refetched, duplicated or replaced.
#[test]
fn crash_after_entry_rename_recognizes_the_output_without_a_second_copy() {
    // A file job whose name is free.
    let c = Case::new();
    let v = c.vault();
    let job = v
        .export_enqueue_file(Case::node(NOTE_ID), c.out.display().to_string(), None)
        .unwrap();
    v.lock().unwrap();
    drop(v);
    c.crash_at("entry-renamed");
    assert_eq!(c.names(), ["note.txt"]);
    assert_eq!(c.job_state(job), (1, 0));
    let fetched = c.fetches();
    let v = c.vault();
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(1));
    assert_eq!(c.fetches(), fetched);
    assert_eq!(c.names(), ["note.txt"]);
    assert_eq!(fs::read(c.out.join("note.txt")).unwrap(), NOTE);
    assert_eq!(c.job_state(job), (2, 1));
    drop(v);

    // A file job whose name the user already holds: the rename went to the
    // alternate. The user's file is untouched and no third copy appears.
    let c = Case::new();
    fs::write(c.out.join("note.txt"), b"user data").unwrap();
    let v = c.vault();
    let job = v
        .export_enqueue_file(Case::node(NOTE_ID), c.out.display().to_string(), None)
        .unwrap();
    v.lock().unwrap();
    drop(v);
    c.crash_at("entry-renamed");
    let alt = format!("note.txt [{}]", &Case::node(NOTE_ID)[..8]);
    assert_eq!(c.names(), ["note.txt".to_string(), alt.clone()]);
    let v = c.vault();
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(1));
    let j = state(&v, job);
    assert_eq!((j.state, j.files_failed), (TransferState::Done, 0), "{j:?}");
    assert_eq!(c.names(), ["note.txt".to_string(), alt.clone()]);
    assert_eq!(fs::read(c.out.join("note.txt")).unwrap(), b"user data");
    assert_eq!(fs::read(c.out.join(&alt)).unwrap(), NOTE);
    drop(v);

    // A tree entry: the first file lands in the staging tree, the job resumes
    // the rest and publishes one complete tree.
    let c = Case::new();
    let job = c.enqueue_tree();
    c.crash_at("entry-renamed");
    let fetched = c.fetches();
    let v = c.vault();
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(1));
    assert_eq!(c.fetches(), fetched + 1, "only the other file is fetched");
    assert_eq!(c.job_state(job), (2, 1));
    assert_eq!(c.names(), ["album"]);
    c.assert_album("album");
}

#[test]
fn a_missing_staged_file_restarts_even_with_a_journaled_prefix() {
    let c = Case::new();
    let v = c.vault();
    let job = v
        .export_enqueue_file(Case::node(NOTE_ID), c.out.display().to_string(), None)
        .unwrap();
    v.lock().unwrap();
    drop(v);
    c.crash_at("entry-staged");
    let names = c.names();
    assert_eq!(names.len(), 1);
    assert!(names[0].starts_with(".ssync-"), "{names:?}");
    // Keep the old inode allocated so the test cannot mistake reuse for a rename.
    fs::rename(c.out.join(&names[0]), c.tmp.path().join("moved-part")).unwrap();
    fs::write(c.out.join("note.txt"), b"user data").unwrap();
    let fetched = c.fetches();
    let v = c.vault();
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(1));
    assert_eq!(c.job_state(job), (2, 1));
    assert_eq!(c.fetches(), fetched, "the cached chunk can rebuild staging");
    assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(0));
    assert_eq!(c.names(), ["note.txt", "note.txt [00000000]"]);
    assert_eq!(fs::read(c.out.join("note.txt")).unwrap(), b"user data");
    assert_eq!(fs::read(c.out.join("note.txt [00000000]")).unwrap(), NOTE);
}

#[test]
fn restart_publishes_only_verified_bytes_after_staging_length_changes() {
    for staged in [b"a single file plus stray bytes".as_slice(), b"a single"] {
        let c = Case::new();
        let v = c.vault();
        let job = v
            .export_enqueue_file(Case::node(NOTE_ID), c.out.display().to_string(), None)
            .unwrap();
        v.lock().unwrap();
        drop(v);
        c.crash_at("entry-staged");
        let names = c.names();
        assert_eq!(names.len(), 1);
        fs::write(c.out.join(&names[0]), staged).unwrap();
        let v = c.vault();
        assert_eq!(v.export_run_queue(10, &Quiet, &CancelToken::new()), Ok(1));
        assert_eq!(c.job_state(job), (2, 1));
        assert_eq!(c.names(), ["note.txt"]);
        assert_eq!(fs::read(c.out.join("note.txt")).unwrap(), NOTE);
    }
}

#[test]
fn unpinned_staging_name_does_not_grant_permission_to_write() {
    let c = Case::new();
    let v = c.vault();
    let job = v
        .export_enqueue_file(Case::node(NOTE_ID), c.out.display().to_string(), None)
        .unwrap();
    v.lock().unwrap();
    drop(v);
    let master = MasterKey::from_bytes(c.key.as_slice().try_into().unwrap());
    let db = open_store_read_only(&c.data(), &master.local_key()).unwrap();
    let staged: String = db
        .query_row(
            "SELECT staged FROM export_entries WHERE job=?1",
            [job],
            |r| r.get(0),
        )
        .unwrap();
    drop(db);
    let user = c.out.join("mine.txt");
    fs::write(&user, b"user data").unwrap();
    fs::hard_link(&user, c.out.join(&staged)).unwrap();
    let v = c.vault();
    let result = v.export_run_queue(10, &Quiet, &CancelToken::new());
    assert_eq!(fs::read(&user).unwrap(), b"user data");
    assert_eq!(fs::read(c.out.join(staged)).unwrap(), b"user data");
    assert_eq!(result, Ok(1));
    assert_eq!(fs::read(c.out.join("note.txt")).unwrap(), NOTE);
    v.export_remove(job).unwrap();
    assert_eq!(fs::read(user).unwrap(), b"user data");
}

/// Removing a job whose tree was renamed before a crash leaves the published
/// tree in place and creates nothing.
#[test]
fn remove_after_a_landed_rename_keeps_the_output_and_creates_nothing() {
    let c = Case::new();
    let job = c.enqueue_tree();
    c.crash_at("tree-renamed");
    let v = c.vault();
    v.export_remove(job).unwrap();
    assert_eq!(c.names(), ["album"]);
    c.assert_album("album");
}
