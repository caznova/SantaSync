//! Simulator-only peers. Inspect the actual encrypted publications after XCTest exits.
use ssync_format::{self as fmt, FileKey, LogRecord, Op, PutNode, VaultHeader, record::FileInfo};
use ssync_net::Remote;
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::{error::Error, process::Command};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
struct Peer {
    server: TestServer,
    header: VaultHeader,
    master: fmt::MasterKey,
    legacy: FileInfo,
    large: FileInfo,
}
impl Peer {
    fn new(supported: bool) -> Result<Self> {
        let server = TestServer::start()?;
        let store = server.store();
        let (header, master, _) = VaultHeader::create("mf4-test-password")?;
        store.create_vault(&header.to_json()?)?;
        let cs = fmt::blob::MIN_CHUNK_SIZE;
        let key = FileKey::generate()?;
        let extra = FileKey::generate()?;
        let publish = |blob: Vec<u8>| -> Result<Vec<u8>> {
            let id = fmt::blob_id(&blob);
            store.put_blob(&id, &blob)?;
            Ok(id.to_vec())
        };
        let legacy = FileInfo {
            size: 1,
            file_key: key.as_bytes().to_vec(),
            chunk_size: cs,
            content_hash: fmt::content_hash(b"L").to_vec(),
            chunk_ids: publish(fmt::seal_chunk(&key, 0, 1, cs, b"L")?)?,
            format_version: 0,
            key_slots: vec![],
            chunk_key_slots: vec![],
            thumb: None,
            media: None,
            chunk_lengths: Vec::new(),
        };
        // A smaller v2 chunk is legal without the framed-read capability.
        let cs = fmt::blob::MAX_CHUNK_SIZE_V2;
        let mut bytes = vec![0x41; cs as usize];
        bytes.push(0x42);
        let mut ids = Vec::new();
        for (k, chunk) in [&key, &extra].into_iter().zip(bytes.chunks(cs as usize)) {
            ids.extend(publish(fmt::blob::seal_chunk_v2(
                k,
                header.vault_id(),
                cs,
                chunk,
                true,
            )?)?);
        }
        let large = FileInfo {
            format_version: 2,
            size: bytes.len() as u64,
            file_key: key.as_bytes().to_vec(),
            key_slots: vec![extra.as_bytes().to_vec()],
            chunk_key_slots: vec![0, 1],
            chunk_ids: ids,
            chunk_size: cs,
            content_hash: fmt::content_hash(&bytes).to_vec(),
            thumb: None,
            media: None,
            chunk_lengths: Vec::new(),
        };
        for (batch, range) in [(1u64, 1u128..=1000), (2, 1001..=1002)] {
            let ops = range
                .map(|n| {
                    Op::put(PutNode {
                        id: n.to_be_bytes().to_vec(),
                        parent_id: vec![0; 16],
                        name: format!("item-{n}"),
                        kind: if n == 1002 {
                            fmt::NodeKind::Dir
                        } else {
                            fmt::NodeKind::File
                        } as i32,
                        file: match n {
                            1002 => None,
                            1001 => Some(large.clone()),
                            _ => Some(legacy.clone()),
                        },
                        ..Default::default()
                    })
                })
                .collect();
            let rec = LogRecord {
                device_id: vec![9; 16],
                device_counter: batch,
                ops,
                ..Default::default()
            };
            let rid = fmt::random_id()?;
            let payload =
                fmt::seal_record_v2(&master.log_key(), header.vault_id(), &rid, &rec, true)?;
            store.append_log(&rid, &payload, Some(batch - 1))?;
        }
        store.set_framed_blob_reads(supported);
        Ok(Self {
            server,
            header,
            master,
            legacy,
            large,
        })
    }
    fn verify(&self, supported: bool) -> Result<()> {
        let store = self.server.store();
        assert_eq!(store.log_head()?, if supported { 6 } else { 2 });
        if supported {
            let mut count = 0;
            for seq in 3..=6 {
                let page = store.read_log(seq - 1, 1, 16 << 20)?;
                let e = &page.entries[0];
                let rec = fmt::open_record(
                    &self.master.log_key(),
                    self.header.vault_id(),
                    &e.record_id,
                    &e.payload,
                )?;
                for op in rec.ops {
                    let Some(fmt::record::op::Kind::Put(p)) = op.kind else {
                        panic!("not a put")
                    };
                    let n = u128::from_be_bytes(p.id.try_into().unwrap());
                    assert_eq!(
                        p.file.as_ref(),
                        Some(if n == 1001 { &self.large } else { &self.legacy })
                    );
                    count += 1;
                }
            }
            assert_eq!(count, 1003);
        }
        Ok(())
    }
}
fn main() -> Result<()> {
    let no = Peer::new(false)?;
    let yes = Peer::new(true)?;
    let mut args = std::env::args_os().skip(1);
    let status = Command::new(args.next().ok_or("expected XCTest command")?)
        .args(args)
        .env("TEST_RUNNER_SSYNC_MF4_NO", no.server.url())
        .env("TEST_RUNNER_SSYNC_MF4_YES", yes.server.url())
        .env("TEST_RUNNER_SSYNC_MF4_TOKEN", TEST_TOKEN)
        .status()?;
    if !status.success() {
        return Err("XCTest failed".into());
    }
    no.verify(false)?;
    yes.verify(true)?;
    println!("MF4: verified heads 2/6 and 1003 persisted file manifests");
    Ok(())
}
