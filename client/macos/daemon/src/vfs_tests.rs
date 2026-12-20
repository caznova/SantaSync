use super::{
    events::Events,
    nfs::Vfs,
    staging::{MARKER, Overlay},
    state::State,
};
use nfsserve::{
    nfs::{filename3, nfsstat3, sattr3, set_size3},
    vfs::NFSFileSystem,
};
use serde_json::json;
use ssync_core::VaultState;
use ssync_net::{HttpRemote, Remote};
use ssync_testserver::{TEST_TOKEN, TestServer};
use ssync_writer::{ImportRetries, Writer};
use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

fn name(s: &str) -> filename3 {
    s.as_bytes().into()
}
fn scan(path: &Path, secret: &[u8]) {
    for entry in fs::read_dir(path).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            scan(&p, secret)
        } else {
            assert!(
                !fs::read(p)
                    .unwrap()
                    .windows(secret.len())
                    .any(|w| w == secret)
            );
        }
    }
}
#[tokio::test]
async fn stage_publish_browse() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let remote = ImportRetries::new(HttpRemote::new(server.url(), TEST_TOKEN).unwrap());
    let (_, key) = Writer::create(&remote, "test password").unwrap();
    let state = State::open(&tmp.path().join("first")).unwrap();
    state
        .vault
        .configure(server.url().into(), TEST_TOKEN.into(), "Mac".into())
        .unwrap();
    state
        .vault
        .unlock_with_recovery_key(key.to_text().to_string())
        .unwrap();
    let events = Events::new(VaultState::Unlocked);
    let stage = Arc::new(Mutex::new(Overlay::new(events.clone()).unwrap()));
    let vfs = Vfs::new(state.vault.clone(), stage.clone(), "suffix".into()).unwrap();
    let root = vfs.root_dir();
    assert_eq!(root, 1);
    let marker = vfs.lookup(root, &name(MARKER)).await.unwrap();
    assert_eq!(vfs.read(marker, 0, 32).await.unwrap(), (vec![], true));
    assert_eq!(vfs.getattr(marker).await.unwrap().mode & 0o222, 0);
    assert_eq!(
        vfs.readdir(root, 0, 4).await.unwrap().entries[0].fileid,
        marker
    );
    assert!(vfs.fsinfo(root).await.is_ok());
    let mut fh = vfs.id_to_fh(marker);
    assert_eq!(vfs.fh_to_id(&fh).unwrap(), marker);
    fh.data[0] ^= 0x80;
    assert!(vfs.fh_to_id(&fh).is_err());
    for n in [".DS_Store", "._foo"] {
        let id = vfs.create_exclusive(root, &name(n)).await.unwrap();
        vfs.write(id, 0, b"metadata").await.unwrap();
        assert_eq!(vfs.read(id, 1, 3).await.unwrap().0, b"eta");
    }
    vfs.rename(root, &name("._foo"), root, &name("._other"))
        .await
        .unwrap();
    vfs.remove(root, &name("._other")).await.unwrap();
    let cooldown = crate::upload_cooldown::UploadCooldown::default();
    assert_eq!(Overlay::flush(&stage, &state, &cooldown, true).unwrap(), 0);
    assert_eq!(server.store().log_head().unwrap(), 0);
    let (dir, _) = vfs.mkdir(root, &name("photos")).await.unwrap();
    let (file, _) = vfs
        .create(dir, &name("temp"), sattr3::default())
        .await
        .unwrap();
    let secret = b"9f492c96 test plaintext never in the SQLCipher or blob store";
    let at = (4 << 20) - 10;
    let mut data = vec![0; at];
    data.extend(secret);
    vfs.write(file, at as u64, secret).await.unwrap();
    vfs.rename(dir, &name("temp"), dir, &name("result"))
        .await
        .unwrap();
    assert_eq!(vfs.lookup(dir, &name("result")).await.unwrap(), file);
    vfs.setattr(
        file,
        sattr3 {
            size: set_size3::size(data.len() as u64),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    scan(&state.dir, secret);
    // Core's floor alone (no local cooldown observation) gates VFS writes too.
    use ssync_writer::WriterTransport;
    let admission = state
        .credentials()
        .unwrap()
        .remote
        .requests()
        .upload_admission()
        .unwrap();
    admission.record(Some(Duration::from_millis(200)));
    let denied = Overlay::flush(&stage, &state, &cooldown, true).unwrap_err();
    assert_eq!(crate::error::safe(&denied)["code"], "upload_busy");
    assert_eq!(server.store().log_head().unwrap(), 0);
    std::thread::sleep(admission.remaining() + Duration::from_millis(10));
    assert_eq!(Overlay::flush(&stage, &state, &cooldown, true).unwrap(), 1);
    assert_eq!(vfs.lookup(dir, &name("result")).await.unwrap(), file);
    assert_eq!(
        vfs.read(file, at as u64, 1024).await.unwrap(),
        (secret.to_vec(), true)
    );
    assert!(matches!(
        vfs.remove(dir, &name("result")).await,
        Err(nfsstat3::NFS3ERR_ROFS)
    ));
    assert!(matches!(
        vfs.rename(dir, &name("result"), root, &name("over")).await,
        Err(nfsstat3::NFS3ERR_ROFS)
    ));
    assert!(matches!(
        vfs.create(dir, &name("result"), Default::default()).await,
        Err(nfsstat3::NFS3ERR_ROFS)
    ));
    assert_eq!(server.store().log_head().unwrap(), 2);
    scan(&state.dir, secret);
    let fresh = State::open(&tmp.path().join("fresh")).unwrap();
    fresh
        .vault
        .configure(server.url().into(), TEST_TOKEN.into(), "Reader".into())
        .unwrap();
    fresh
        .vault
        .unlock_with_password("test password".into())
        .unwrap();
    assert_eq!(fresh.vault.sync_now().unwrap().applied_records, 2);
    let fresh_stage = Arc::new(Mutex::new(Overlay::new(events).unwrap()));
    let view = Vfs::new(fresh.vault.clone(), fresh_stage, "new".into()).unwrap();
    assert!(view.fh_to_id(&vfs.id_to_fh(file)).is_err());
    let listed = view.readdir(root, marker, 1).await.unwrap();
    assert!(listed.end);
    assert_eq!(listed.entries[0].name.as_ref(), b"photos");
    let dir = view.lookup(root, &name("photos")).await.unwrap();
    let f = view.lookup(dir, &name("result")).await.unwrap();
    assert_eq!(
        view.read(f, at as u64 + 5, 10).await.unwrap(),
        (secret[5..15].to_vec(), false)
    );
    assert!(view.lookup(root, &name(".DS_Store")).await.is_err());
    scan(&fresh.dir, secret);
    let id = vfs.create_exclusive(root, &name("timer")).await.unwrap();
    vfs.write(id, 0, b"inactivity").await.unwrap();
    assert_eq!(Overlay::flush(&stage, &state, &cooldown, false).unwrap(), 0);
    std::thread::sleep(Duration::from_millis(820));
    assert_eq!(Overlay::flush(&stage, &state, &cooldown, false).unwrap(), 1);
}

const MIB: usize = 1 << 20;
const BLOCK: usize = 4 * MIB;

struct RamFile(Vec<u8>);
impl ssync_core::ByteSource for RamFile {
    fn len(&self) -> ssync_core::Result<u64> {
        Ok(self.0.len() as u64)
    }
    fn read(&self, at: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
        Ok(self.0[at as usize..at as usize + len as usize].to_vec())
    }
}
impl ssync_core::TransferProgress for RamFile {
    fn on_progress(&self, _: u64, _: u64) {}
}
impl RamFile {
    fn publish(&self, state: &State) -> String {
        let req = ssync_core::UploadRequest {
            parent_id: ssync_core::ROOT_ID.into(),
            name: "blocks".into(),
            mime: String::new(),
            size: self.0.len() as u64,
            mtime_ms: 123,
            taken_at_ms: 0,
            width: 0,
            height: 0,
            duration_ms: 0,
            thumb: None,
            conflict_policy: ssync_core::ConflictPolicy::Overwrite,
        };
        state
            .vault
            .upload_stream(req, self, self, &Default::default())
            .unwrap()
            .node
            .id
    }
}
struct Fixture {
    state: State,
    file: RamFile,
    node: String,
    _tmp: tempfile::TempDir,
    _server: TestServer,
}
impl Fixture {
    fn new(size: usize) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let server = TestServer::start().unwrap();
        let remote = ImportRetries::new(HttpRemote::new(server.url(), TEST_TOKEN).unwrap());
        let (_, key) = Writer::create(&remote, "test password").unwrap();
        let state = State::open(&tmp.path().join("data")).unwrap();
        state
            .vault
            .configure(server.url().into(), TEST_TOKEN.into(), "Mac".into())
            .unwrap();
        state
            .vault
            .unlock_with_recovery_key(key.to_text().to_string())
            .unwrap();
        let mut file = RamFile(vec![0; size]);
        blake3::Hasher::new()
            .update(&ssync_format::random_id().unwrap())
            .finalize_xof()
            .fill(&mut file.0);
        let node = file.publish(&state);
        Self {
            state,
            file,
            node,
            _tmp: tmp,
            _server: server,
        }
    }
    async fn view(&self) -> (Arc<Vfs>, u64) {
        let stage = Overlay::new(Events::new(VaultState::Unlocked)).unwrap();
        let vfs = Vfs::new(
            self.state.vault.clone(),
            Arc::new(Mutex::new(stage)),
            "test".into(),
        )
        .unwrap();
        let id = vfs.lookup(1, &name("blocks")).await.unwrap();
        (Arc::new(vfs), id)
    }
}

// Hold a completed Core read before the cache can accept its buffer. Dropping
// the release sender also unblocks the worker if an assertion fails.
fn hold_read(
    vfs: &Vfs,
    block: u64,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (started, entered) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let gate = Mutex::new(Some((started, wait)));
    vfs.cache.on_read(Arc::new(move |index| {
        if index == block
            && let Some((started, wait)) = gate.lock().unwrap().take()
        {
            let _ = started.send(());
            let _ = wait.recv_timeout(Duration::from_secs(30));
        }
    }));
    (entered, release)
}
async fn until(mut check: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn overlapping_reads_share_fetch_and_hit_lookahead() {
    let mut fixture = Fixture::new(2 * BLOCK + 401);
    let (vfs, id) = fixture.view().await;
    let (entered, release) = hold_read(&vfs, 0);
    let mut readers = Vec::new();
    for at in [0, MIB / 2, MIB, 2 * MIB] {
        let vfs = vfs.clone();
        readers.push((
            at,
            tokio::spawn(async move { vfs.read(id, at as u64, MIB as u32).await }),
        ));
    }
    entered.await.unwrap();
    until(|| vfs.cache.waiters(0) == 4 && vfs.cache.cached_blocks() == 2).await;
    release.send(()).unwrap();
    let data = &fixture.file.0;
    for (at, task) in readers {
        let (bytes, eof) = task.await.unwrap().unwrap();
        assert!(bytes == data[at..at + MIB] && !eof);
    }
    for slice in [128 << 10, MIB] {
        for at in (0..data.len()).step_by(slice) {
            let end = (at + slice).min(data.len());
            let (bytes, eof) = vfs.read(id, at as u64, slice as u32).await.unwrap();
            assert!(bytes == data[at..end]);
            assert_eq!(eof, end == data.len());
        }
    }
    let at = BLOCK - 11;
    let (bytes, eof) = vfs.read(id, at as u64, (BLOCK + 24) as u32).await.unwrap();
    assert!(bytes == data[at..at + BLOCK + 24] && !eof);
    for at in [data.len() as u64, u64::MAX] {
        assert_eq!(vfs.read(id, at, 128).await.unwrap(), (vec![], true));
    }
    assert_eq!(vfs.read(id, 0, 0).await.unwrap(), (vec![], false));
    assert_eq!(vfs.cache.reads(), 3);
    assert_eq!(vfs.cache.cached_bytes(), data.len());
    scan(&fixture.state.dir, &data[..32]);
    scan(&fixture.state.dir.join("blobs"), &data[BLOCK..BLOCK + 32]);

    // Same id, mtime and length; only the Core sequence changes.
    fixture.file.0[0] ^= 0xff;
    assert_eq!(fixture.file.publish(&fixture.state), fixture.node);
    assert_eq!(
        vfs.read(id, 0, 1).await.unwrap(),
        (vec![fixture.file.0[0]], false)
    );
    until(|| vfs.cache.cached_blocks() == 3).await;
    assert_eq!(vfs.cache.reads(), 6);
    fixture.state.vault.lock().unwrap();
    assert!(matches!(
        vfs.read(id, 0, 1).await,
        Err(nfsstat3::NFS3ERR_STALE)
    ));
    assert_eq!(vfs.cache.cached_bytes(), 0);
    assert_eq!(vfs.cache.cached_blocks(), 0);
}

#[tokio::test]
async fn cache_evicts_oldest_block_at_budget() {
    let fixture = Fixture::new(9 * BLOCK);
    let (vfs, id) = fixture.view().await;
    // Descending reads leave every lookahead already resident.
    for i in (0..9).rev() {
        let at = i * BLOCK;
        assert_eq!(
            vfs.read(id, at as u64, 1).await.unwrap().0,
            [fixture.file.0[at]]
        );
        assert!(vfs.cache.cached_bytes() <= 32 * MIB);
    }
    assert_eq!(vfs.cache.cached_blocks(), 8);
    assert_eq!(vfs.cache.reads(), 9);
    vfs.read(id, (8 * BLOCK) as u64, 1).await.unwrap();
    assert_eq!(vfs.cache.reads(), 10);
}

#[test]
fn purge_cancels_queued_work_and_discards_unwinding_reads() {
    // Force one lookahead into Core and leave the other queued in spawn_blocking.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    rt.block_on(async {
        let fixture = Fixture::new(2 * BLOCK + 401);
        for drop_owner in [false, true] {
            let (vfs, id) = fixture.view().await;
            let cache = vfs.cache.clone();
            let (entered, release) = hold_read(&vfs, 1);
            let reader = vfs.clone();
            let count = if drop_owner { 1 } else { BLOCK as u32 + 1 };
            let demand = tokio::spawn(async move { reader.read(id, 0, count).await });
            entered.await.unwrap();
            assert_eq!(cache.cached_blocks(), 1);
            assert_eq!(cache.reads(), 2);
            if drop_owner {
                assert!(demand.await.unwrap().is_ok());
                drop(vfs);
            } else {
                until(|| cache.waiters(1) == 1).await;
                let mut queued = vfs.read(id, 0, 1);
                tokio::select! {
                    biased;
                    _ = &mut queued => panic!("metadata query passed stalled worker"),
                    _ = tokio::task::yield_now() => (),
                }
                vfs.purge_cache();
                assert!(matches!(queued.await, Err(nfsstat3::NFS3ERR_STALE)));
                assert!(matches!(
                    demand.await.unwrap(),
                    Err(nfsstat3::NFS3ERR_STALE)
                ));
                assert!(matches!(
                    vfs.read(id, 0, 1).await,
                    Err(nfsstat3::NFS3ERR_STALE)
                ));
            }
            assert_eq!(cache.cached_bytes(), 0);
            assert_eq!(cache.cached_blocks(), 0);
            release.send(()).unwrap();
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            assert_eq!(cache.reads(), 2);
            assert_eq!(cache.cached_blocks(), 0);
        }
    });
}

#[tokio::test]
async fn read_only_volume_refuses_changes_except_finder_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let remote = ImportRetries::new(HttpRemote::new(server.url(), TEST_TOKEN).unwrap());
    let (_, key) = Writer::create(&remote, "test password").unwrap();
    let state = State::open(&tmp.path().join("data")).unwrap();
    state
        .vault
        .configure(server.url().into(), TEST_TOKEN.into(), "Mac".into())
        .unwrap();
    state
        .vault
        .unlock_with_recovery_key(key.to_text().to_string())
        .unwrap();
    let events = Events::new(VaultState::Unlocked);
    let stage = Arc::new(Mutex::new(Overlay::new(events.clone()).unwrap()));
    let vfs = Vfs::new(state.vault.clone(), stage, "ro".into()).unwrap();
    let root = vfs.root_dir();
    let (dir, _) = vfs.mkdir(root, &name("pending")).await.unwrap();
    let notes = vfs.create_exclusive(dir, &name("notes.txt")).await.unwrap();
    vfs.create_exclusive(dir, &name("other.txt")).await.unwrap();
    // A published vault file at the root, so a rename can target a node outside the overlay.
    RamFile(b"vault".to_vec()).publish(&state);
    let vault_id = vfs.lookup(root, &name("blocks")).await.unwrap();
    assert!(events.set_read_only(events.credential_epoch()));

    // New items and changes to staged ones are refused like a read-only volume: a write
    // that can never be sent with this token is never staged in plaintext RAM.
    assert!(matches!(
        vfs.mkdir(root, &name("new")).await,
        Err(nfsstat3::NFS3ERR_ROFS)
    ));
    assert!(matches!(
        vfs.create_exclusive(root, &name("file")).await,
        Err(nfsstat3::NFS3ERR_ROFS)
    ));
    assert!(matches!(
        vfs.create(root, &name("file"), sattr3::default()).await,
        Err(nfsstat3::NFS3ERR_ROFS)
    ));
    assert!(matches!(
        vfs.write(notes, 0, b"late").await,
        Err(nfsstat3::NFS3ERR_ROFS)
    ));
    let truncate = sattr3 {
        size: set_size3::size(0),
        ..Default::default()
    };
    assert!(matches!(
        vfs.setattr(notes, truncate).await,
        Err(nfsstat3::NFS3ERR_ROFS)
    ));
    assert!(matches!(
        vfs.remove(dir, &name("notes.txt")).await,
        Err(nfsstat3::NFS3ERR_ROFS)
    ));
    assert!(matches!(
        vfs.rename(dir, &name("notes.txt"), root, &name("moved.txt"))
            .await,
        Err(nfsstat3::NFS3ERR_ROFS)
    ));
    // Overwriting another staged item is a change to that item too.
    assert!(matches!(
        vfs.rename(dir, &name("other.txt"), dir, &name("notes.txt"))
            .await,
        Err(nfsstat3::NFS3ERR_ROFS)
    ));
    assert!(vfs.lookup(dir, &name("other.txt")).await.is_ok());

    // Finder metadata never leaves this Mac and keeps working; reads are unaffected.
    let ds = vfs
        .create_exclusive(root, &name(".DS_Store"))
        .await
        .unwrap();
    vfs.write(ds, 0, b"finder").await.unwrap();
    vfs.rename(root, &name(".DS_Store"), root, &name("._DS_Store"))
        .await
        .unwrap();
    vfs.remove(root, &name("._DS_Store")).await.unwrap();
    assert_eq!(vfs.read(notes, 0, 16).await.unwrap(), (vec![], true));

    // A token rotation (which resets read_only) restores writes to the staged item.
    assert!(events.reset(json!({}), true));
    assert!(!events.read_only());
    vfs.write(notes, 0, b"back").await.unwrap();
    assert_eq!(vfs.read(notes, 0, 4).await.unwrap().0, b"back");
    // A staged item still cannot be renamed over a published vault file (and must not panic).
    assert!(matches!(
        vfs.rename(dir, &name("other.txt"), root, &name("blocks"))
            .await,
        Err(nfsstat3::NFS3ERR_ROFS)
    ));
    assert!(vfs.lookup(root, &name("blocks")).await.is_ok());
    assert_eq!(vfs.lookup(root, &name("blocks")).await.unwrap(), vault_id);
}

#[tokio::test]
async fn directory_mtime_advances_on_catalog_and_overlay_mutations_and_blocks_trash_name() {
    let f = Fixture::new(64);
    let events = Events::new(VaultState::Unlocked);
    let stage = Arc::new(Mutex::new(Overlay::new(events.clone()).unwrap()));
    let vfs = Vfs::new(f.state.vault.clone(), stage.clone(), "suffix".into()).unwrap();
    let root = vfs.root_dir();

    let ts = |a: &nfsserve::nfs::fattr3| {
        u64::from(a.mtime.seconds) * 1_000_000_000 + u64::from(a.mtime.nseconds)
    };
    let t0 = ts(&vfs.getattr(root).await.unwrap());
    assert!(t0 > 0);

    // Reserved `.ssync-trash` at root is blocked across create, create_exclusive, mkdir, and rename.
    assert!(matches!(
        vfs.create(root, &name(ssync_core::TRASH_DIR_NAME), sattr3::default()).await,
        Err(nfsstat3::NFS3ERR_ACCES)
    ));
    assert!(matches!(
        vfs.create_exclusive(root, &name(ssync_core::TRASH_DIR_NAME)).await,
        Err(nfsstat3::NFS3ERR_ACCES)
    ));
    assert!(matches!(
        vfs.mkdir(root, &name(ssync_core::TRASH_DIR_NAME)).await,
        Err(nfsstat3::NFS3ERR_ACCES)
    ));

    let (staged, _) = vfs.create(root, &name("draft.txt"), sattr3::default()).await.unwrap();
    let t1 = ts(&vfs.getattr(root).await.unwrap());
    assert!(t1 > t0, "overlay insert advances directory mtime");

    assert!(matches!(
        vfs.rename(root, &name("draft.txt"), root, &name(ssync_core::TRASH_DIR_NAME)).await,
        Err(nfsstat3::NFS3ERR_ACCES)
    ));
    let _ = staged;

    vfs.rename(root, &name("draft.txt"), root, &name("draft2.txt")).await.unwrap();
    let t2 = ts(&vfs.getattr(root).await.unwrap());
    assert!(t2 > t1, "overlay rename advances directory mtime");

    // Out-of-band catalog change (such as trash/restore/move/sync) advances directory mtime.
    events.synced(&ssync_core::SyncResult {
        head_seq: 99,
        applied_records: 1,
        rejected_records: 0,
        changed: true,
    });
    let t3 = ts(&vfs.getattr(root).await.unwrap());
    assert!(t3 > t2, "out-of-band catalog sync advances directory mtime");
}

#[tokio::test]
async fn new_folder_can_be_renamed_after_auto_flush() {
    let f = Fixture::new(64);
    let events = Events::new(VaultState::Unlocked);
    let stage = Arc::new(Mutex::new(Overlay::new(events).unwrap()));
    let vfs = Vfs::new(f.state.vault.clone(), stage.clone(), "suffix".into()).unwrap();
    let root = vfs.root_dir();
    let cooldown = crate::upload_cooldown::UploadCooldown::default();

    // Finder / file manager creates "New Folder" and background 800ms flush commits it before user finishes typing.
    let (folder_id, _) = vfs.mkdir(root, &name("New Folder")).await.unwrap();
    Overlay::flush(&stage, &f.state, &cooldown, true).unwrap();
    assert!(!stage.lock().unwrap().items.contains_key(&folder_id));

    // User finishes inline rename from "New Folder" -> "Projects": must succeed and keep the same filehandle id.
    vfs.rename(root, &name("New Folder"), root, &name("Projects"))
        .await
        .unwrap();
    assert!(vfs.lookup(root, &name("New Folder")).await.is_err());
    assert_eq!(vfs.lookup(root, &name("Projects")).await.unwrap(), folder_id);

    // Colliding rename onto an existing node is still rejected without clobbering.
    assert!(matches!(
        vfs.rename(root, &name("Projects"), root, &name("blocks")).await,
        Err(nfsstat3::NFS3ERR_EXIST)
    ));
}
