//! Test writer for the device playback phase. Both versions' blobs were uploaded by import.
use anyhow::{Result, ensure};
use ssync_format::{
    LogRecord, Op, VaultHeader, open_record, random_id, record::op::Kind, seal_record,
    seal_record_v2,
};
use ssync_net::{HttpRemote, Remote};
use std::env;

fn main() -> Result<()> {
    let [url, original, alternate]: [String; 3] =
        env::args().skip(1).collect::<Vec<_>>().try_into().unwrap();
    let remote = HttpRemote::new(&url, &env::var("SSYNC_FIXTURE_TOKEN")?)?;
    let header = VaultHeader::from_json(&remote.get_vault()?.unwrap().bytes)?;
    let key = header
        .open_with_password(&env::var("SSYNC_PASSWORD")?)?
        .log_key();
    let mut cursor = 0;
    let (mut target, mut donor) = (None, None);
    loop {
        let page = remote.read_log(cursor, 256, 32 << 20)?;
        for entry in page.entries {
            let record = open_record(&key, header.vault_id(), &entry.record_id, &entry.payload)?;
            for op in record.ops {
                if let Some(Kind::Put(mut node)) = op.kind {
                    if node.name == original {
                        node.base_seq = entry.seq;
                        target = Some(node);
                    } else if node.name == alternate {
                        donor = node.file;
                    }
                }
            }
            cursor = entry.seq;
        }
        if cursor == page.head_seq {
            break;
        }
    }
    let mut node = target.unwrap();
    let prior = node.file.take().unwrap();
    let mut next = donor.unwrap();
    ensure!(prior.size == next.size && prior.content_hash != next.content_hash);
    ensure!(prior.thumb.is_some() == next.thumb.is_some());
    next.media = prior.media.clone();
    node.file = Some(next);
    let record = LogRecord {
        device_id: random_id()?.to_vec(),
        device_counter: 1,
        ops: vec![Op::put(node)],
        ..Default::default()
    };
    let id = random_id()?;
    let payload = if record.requires_v2_writer() {
        let framed = remote.stats()?.has_capability("blob_16m_framed");
        seal_record_v2(&key, header.vault_id(), &id, &record, framed)?
    } else {
        seal_record(&key, header.vault_id(), &id, &record)?
    };
    remote.append_log(&id, &payload, Some(cursor))?;
    Ok(())
}
