use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use prost::Message;
use ssync_format::record::{
    FileInfo, MAX_OPS_PER_RECORD, MAX_RECORD_PLAINTEXT, MAX_RECORD_PLAINTEXT_V2, op,
};
use ssync_format::{
    Hash, Id, LogRecord, MemoryStore, ROOT_ID, RecoveryKey, VaultHeader, apply_record,
    blob::open_file_chunk, open_record, open_thumb, verify_blob_id,
};
use ssync_net::{MemoryRemote, Remote};
use ssync_writer::Writer;

pub struct Fixture {
    pub header: VaultHeader,
    pub recovery: RecoveryKey,
}
pub fn fixture() -> &'static Fixture {
    static SHARED: OnceLock<Fixture> = OnceLock::new();
    SHARED.get_or_init(|| {
        let (header, _, recovery) = VaultHeader::create("shared test password").unwrap();
        Fixture { header, recovery }
    })
}

pub fn server() -> MemoryRemote {
    let remote = MemoryRemote::new();
    remote
        .create_vault(&fixture().header.to_json().unwrap())
        .unwrap();
    remote
}
pub fn writer(remote: &dyn ssync_writer::WriterTransport) -> Writer<'_> {
    Writer::join_with_recovery_key(remote, &fixture().recovery).unwrap()
}

/// Raw SQLCipher access to `writer.db`, as anyone holding the vault key could do.
pub fn writer_db(state: &Path) -> rusqlite::Connection {
    let fx = fixture();
    let key = fx
        .header
        .open_with_recovery_key(&fx.recovery)
        .unwrap()
        .local_key();
    let hex: String = key.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
    let db = rusqlite::Connection::open(state.join("writer.db")).unwrap();
    db.execute_batch(&format!(
        "PRAGMA key = \"x'{hex}'\"; PRAGMA temp_store=MEMORY;"
    ))
    .unwrap();
    db
}

pub fn records(remote: &dyn Remote) -> Vec<(u64, LogRecord)> {
    let fx = fixture();
    let key = fx
        .header
        .open_with_recovery_key(&fx.recovery)
        .unwrap()
        .log_key();
    let mut out = Vec::new();
    let mut ids = HashSet::new();
    let mut seq = 0;
    loop {
        let page = remote.read_log(seq, 2, 4 << 20).unwrap();
        for e in page.entries {
            assert_eq!(e.seq, seq + 1);
            seq = e.seq;
            assert!(ids.insert(e.record_id), "repeated record id");
            let r = open_record(&key, fx.header.vault_id(), &e.record_id, &e.payload).unwrap();
            assert!((1..=MAX_OPS_PER_RECORD).contains(&r.ops.len()));
            let limit = if r.requires_v2_writer() {
                MAX_RECORD_PLAINTEXT_V2
            } else {
                MAX_RECORD_PLAINTEXT
            };
            assert!(r.encoded_len() <= limit);
            out.push((seq, r));
        }
        if seq == page.head_seq {
            break;
        }
    }
    out
}

pub fn decrypt(remote: &dyn Remote, file: &FileInfo) -> Vec<u8> {
    let mut content = Vec::new();
    let vault_id = fixture().header.vault_id();
    for i in 0..file.chunk_id_count() as u64 {
        let id = file.chunk_id(i).unwrap();
        let blob = remote.get_blob(&id).unwrap();
        content.extend(open_file_chunk(file, vault_id, i, &blob).unwrap());
    }
    assert_eq!(content.len() as u64, file.size);
    assert_eq!(
        blake3::hash(&content).as_bytes().as_slice(),
        file.content_hash
    );
    content
}

pub fn thumbnail(remote: &dyn Remote, file: &FileInfo) -> Vec<u8> {
    let id: Hash = file
        .thumb
        .as_ref()
        .unwrap()
        .blob_id
        .as_slice()
        .try_into()
        .unwrap();
    let blob = remote.get_blob(&id).unwrap();
    verify_blob_id(&blob, &id).unwrap();
    open_thumb(&file.file_key().unwrap(), &blob).unwrap()
}

/// Compare logical snapshots (random record/node ids, keys and ciphertext intentionally
/// differ). Also verify the much stronger invariants on each run before discarding those ids.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Item {
    Dir,
    File(Vec<u8>),
}
pub fn snapshot(remote: &MemoryRemote) -> BTreeMap<PathBuf, Item> {
    let mut store = MemoryStore::new();
    let mut paths = HashMap::from([(ROOT_ID, PathBuf::from("/"))]);
    let mut out = BTreeMap::new();
    let mut blobs = HashSet::new();
    let mut keys = HashSet::new();
    let mut counters = HashMap::new();
    for (seq, r) in records(remote) {
        assert_eq!(r.device_id.len(), 16);
        let next = counters.entry(r.device_id.clone()).or_insert(1);
        assert_eq!(r.device_counter, *next);
        *next += 1;
        for op in &r.ops {
            let Some(op::Kind::Put(put)) = &op.kind else {
                panic!("not a put")
            };
            assert_eq!(put.base_seq, 0);
            let id: Id = put.id.as_slice().try_into().unwrap();
            let parent: Id = put.parent_id.as_slice().try_into().unwrap();
            let path = paths
                .get(&parent)
                .expect("folder before contents")
                .join(&put.name);
            assert!(paths.insert(id, path.clone()).is_none(), "overwrote a node");
            let item = if let Some(f) = &put.file {
                assert!(keys.insert(blake3::hash(&f.file_key)), "reused file key");
                for n in 0..f.chunk_id_count() {
                    blobs.insert(f.chunk_id(n as u64).unwrap());
                }
                if let Some(t) = &f.thumb {
                    blobs.insert(t.blob_id.as_slice().try_into().unwrap());
                    thumbnail(remote, f);
                }
                Item::File(decrypt(remote, f))
            } else {
                Item::Dir
            };
            assert!(
                out.insert(path, item).is_none(),
                "duplicate path in non-colliding test tree"
            );
        }
        let outcomes = apply_record(&mut store, seq, &r).unwrap();
        assert!(outcomes.iter().all(|o| matches!(
            o,
            ssync_format::index::OpOutcome::Created {
                reparented_to_root: false,
                ..
            }
        )));
    }
    assert_eq!(store.len(), out.len());
    assert_eq!(
        remote.blob_ids().into_iter().collect::<HashSet<_>>(),
        blobs,
        "unexpected unreferenced blobs"
    );
    out
}

pub fn file_info(remote: &MemoryRemote, name: &str) -> Vec<FileInfo> {
    records(remote)
        .into_iter()
        .flat_map(|(_, r)| r.ops)
        .filter_map(|op| match op.kind {
            Some(op::Kind::Put(p)) if p.name == name => p.file,
            _ => None,
        })
        .collect()
}

pub fn put_files(root: &Path, files: &[(&str, &[u8])]) {
    for &(name, data) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
}
