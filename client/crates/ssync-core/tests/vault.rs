#[path = "../../ssync-format/tests/support/peer_record.rs"]
mod peer_record;

use ssync_core::{ROOT_ID, Vault};
use ssync_format::{
    self as fmt, FileKey, LogRecord, MasterKey, Op, PutNode, RecoveryKey, VaultHeader,
    record::{FileInfo, Thumb},
};
use ssync_net::{MemoryRemote, Remote};
use std::{path::PathBuf, sync::LazyLock};
use tempfile::TempDir;

const JPEG: &[u8] = include_bytes!("assets/red.jpg");
const CS: usize = fmt::blob::MIN_CHUNK_SIZE as usize;
const URL: &str = "http://example.invalid";
const TOKEN: &str = "0123456789abcdef0123456789abcdef";
static SECRETS: LazyLock<(VaultHeader, MasterKey, RecoveryKey)> =
    LazyLock::new(|| VaultHeader::create("pass phrase").unwrap());
fn id(n: u64) -> fmt::Id {
    u128::from(n).to_be_bytes()
}
fn text(n: u64) -> String {
    hex::encode(id(n))
}
fn dir(n: u64, parent: u64, name: &str) -> Op {
    Op::put(PutNode {
        id: id(n).to_vec(),
        parent_id: id(parent).to_vec(),
        kind: fmt::NodeKind::Dir as i32,
        name: name.into(),
        ..Default::default()
    })
}
fn file(n: u64, parent: u64, name: &str, f: FileInfo) -> Op {
    Op::put(PutNode {
        id: id(n).to_vec(),
        parent_id: id(parent).to_vec(),
        kind: fmt::NodeKind::File as i32,
        name: name.into(),
        file: Some(f),
        ..Default::default()
    })
}
fn edit(op: &mut Op) -> &mut PutNode {
    match &mut op.kind {
        Some(fmt::record::op::Kind::Put(p)) => p,
        _ => panic!("not a put"),
    }
}
/// Open an encrypted store the way an attacker with the key would: raw SQLCipher, no core code.
fn keyed(path: &std::path::Path, master: &MasterKey) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(&format!(
        "PRAGMA key = \"x'{}'\"; PRAGMA cipher_page_size=16384; PRAGMA temp_store=MEMORY;",
        hex::encode(master.local_key().as_bytes())
    ))
    .unwrap();
    db
}
struct Fixture {
    tmp: TempDir,
    remote: MemoryRemote,
}
impl Fixture {
    fn new() -> Self {
        let remote = MemoryRemote::new();
        remote.create_vault(&SECRETS.0.to_json().unwrap()).unwrap();
        Self {
            tmp: tempfile::tempdir().unwrap(),
            remote,
        }
    }
    fn open(&self) -> Vault {
        self.open_remote(self.remote.clone())
    }
    fn open_remote(&self, remote: impl Remote + 'static) -> Vault {
        Vault::open_with_remote(
            self.tmp.path().join("data").to_str().unwrap().into(),
            self.tmp.path().join("cache").to_str().unwrap().into(),
            Box::new(remote),
        )
        .unwrap()
    }
    fn configured() -> (Self, Vault) {
        let f = Self::new();
        let v = f.open();
        v.configure(URL.into(), TOKEN.into(), "device".into())
            .unwrap();
        v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
            .unwrap();
        (f, v)
    }
    fn append(&self, ops: Vec<Op>) -> u64 {
        self.append_with(ops, |rid, rec| {
            fmt::seal_record(&SECRETS.1.log_key(), SECRETS.0.vault_id(), rid, rec).unwrap()
        })
    }
    /// Simulate an authenticated peer for reader tests that deliberately supply invalid names.
    /// A conforming local writer must not be used to construct those frames (FORMAT 5.1).
    fn append_from_peer(&self, ops: Vec<Op>) -> u64 {
        self.append_with(ops, |rid, rec| {
            peer_record::frame(&SECRETS.1.log_key(), SECRETS.0.vault_id(), rid, rec)
        })
    }
    fn append_with(
        &self,
        ops: Vec<Op>,
        frame: impl FnOnce(&fmt::Id, &LogRecord) -> Vec<u8>,
    ) -> u64 {
        let seq = self.remote.log_head().unwrap() + 1;
        let rec = LogRecord {
            device_id: id(99).to_vec(),
            device_counter: seq,
            ops,
            ..Default::default()
        };
        let rid = fmt::random_id().unwrap();
        let bytes = frame(&rid, &rec);
        self.remote.append_log(&rid, &bytes, Some(seq - 1)).unwrap()
    }
    fn info(&self, plain: &[u8], thumb: Option<&[u8]>) -> FileInfo {
        let key = FileKey::generate().unwrap();
        let mut ids = Vec::new();
        for (i, p) in plain.chunks(CS).enumerate() {
            let blob = fmt::seal_chunk(&key, i as u64, plain.len() as u64, CS as u32, p).unwrap();
            let id = fmt::blob_id(&blob);
            self.remote.put_blob(&id, &blob).unwrap();
            ids.extend_from_slice(&id);
        }
        let thumb = thumb.map(|jpeg| {
            let blob = fmt::seal_thumb(&key, jpeg).unwrap();
            let id = fmt::blob_id(&blob);
            self.remote.put_blob(&id, &blob).unwrap();
            Thumb {
                blob_id: id.to_vec(),
                width: 1,
                height: 1,
            }
        });
        FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size: plain.len() as u64,
            content_hash: fmt::content_hash(plain).to_vec(),
            file_key: key.as_bytes().to_vec(),
            chunk_size: CS as u32,
            chunk_ids: ids,
            thumb,
            media: None,
            chunk_lengths: Vec::new(),
        }
    }
    fn blob_path(&self, id: fmt::Hash) -> PathBuf {
        let hex = hex::encode(id);
        self.tmp
            .path()
            .join("cache/blobs")
            .join(&hex[..2])
            .join(hex)
    }
    fn db(&self) -> rusqlite::Connection {
        keyed(&self.tmp.path().join("data/store.db"), &SECRETS.1)
    }
}
#[path = "cases/adaptive_writer.rs"]
mod adaptive_writer;
#[path = "cases/atrest.rs"]
mod atrest;
#[path = "cases/call_atomicity.rs"]
mod call_atomicity;
#[path = "cases/cancellation.rs"]
mod cancellation;
#[path = "cases/catalog_review.rs"]
mod catalog_review;
#[path = "cases/checkpoint.rs"]
mod checkpoint;
#[path = "cases/content.rs"]
mod content;
#[path = "cases/core24.rs"]
mod core24;
#[path = "cases/core26.rs"]
mod core26;
#[path = "cases/devices.rs"]
mod devices;
#[path = "cases/equivalence.rs"]
mod equivalence;
#[path = "cases/export_queue.rs"]
mod export_queue;
#[path = "cases/focus_consumers.rs"]
mod focus_consumers;
#[path = "cases/format_v2.rs"]
mod format_v2;
#[path = "cases/http.rs"]
mod http;
#[path = "cases/index.rs"]
mod index;
#[path = "cases/inventory_scale.rs"]
mod inventory_scale;
#[path = "cases/legacy_store.rs"]
mod legacy_store;
#[path = "cases/managed.rs"]
mod managed;
#[path = "cases/parity.rs"]
mod parity;
#[path = "cases/pins.rs"]
mod pins;
#[path = "cases/policy_focus.rs"]
mod policy_focus;
#[path = "cases/q1_delta_ops.rs"]
mod q1_delta_ops;
#[path = "cases/q1_delta_scale.rs"]
mod q1_delta_scale;
#[path = "cases/queue_recovery.rs"]
mod queue_recovery;
#[path = "cases/readers.rs"]
mod readers;
#[path = "cases/refresh.rs"]
mod refresh;
#[path = "cases/review.rs"]
mod review;
#[path = "cases/review11.rs"]
mod review11;
#[path = "cases/review13.rs"]
mod review13;
#[path = "cases/review15.rs"]
mod review15;
#[path = "cases/review17.rs"]
mod review17;
#[path = "cases/review19.rs"]
mod review19;
#[path = "cases/review21.rs"]
mod review21;
#[path = "cases/review23.rs"]
mod review23;
#[path = "cases/review9.rs"]
mod review9;
#[path = "cases/scale.rs"]
mod scale;
#[path = "cases/tap.rs"]
mod tap;
#[path = "cases/transfer_queue.rs"]
mod transfer_queue;
#[path = "cases/two_way.rs"]
mod two_way;
#[path = "cases/v2_move.rs"]
mod v2_move;
#[path = "cases/wave10.rs"]
mod wave10;
#[path = "cases/wave12.rs"]
mod wave12;
#[path = "cases/writer_wire.rs"]
mod writer_wire;
