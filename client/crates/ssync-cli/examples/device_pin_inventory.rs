//! Synthetic device-fixture oracle: authenticated manifest references -> physical blob lengths.
//! Never reads the phone's accounting tables or prints keys.
use anyhow::{Result, ensure};
use ssync_format::{VaultHeader, open_record, record::op::Kind};
use ssync_net::{HttpRemote, Remote};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
};

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    ensure!(args.len() == 2, "URL and pin folder name required");
    let remote = HttpRemote::new(&args[0], &env::var("SSYNC_FIXTURE_TOKEN")?)?;
    let header = VaultHeader::from_json(&remote.get_vault()?.unwrap().bytes)?;
    let key = header
        .open_with_password(&env::var("SSYNC_PASSWORD")?)?
        .log_key();
    let mut nodes = BTreeMap::new();
    let mut cursor = 0;
    loop {
        let page = remote.read_log(cursor, 256, 32 << 20)?;
        for entry in page.entries {
            let record = open_record(&key, header.vault_id(), &entry.record_id, &entry.payload)?;
            for op in record.ops {
                match op.kind {
                    Some(Kind::Put(node)) => {
                        nodes.insert(node.id.clone(), node);
                    }
                    _ => anyhow::bail!("oracle requires the initial put-only synthetic fixture"),
                }
            }
            cursor = entry.seq;
        }
        if cursor == page.head_seq {
            break;
        }
    }
    let roots: Vec<_> = nodes.values().filter(|n| n.name == args[1]).collect();
    ensure!(roots.len() == 1, "unique pin folder required");
    let mut covered = BTreeSet::from([roots[0].id.clone()]);
    loop {
        let before = covered.len();
        for node in nodes.values() {
            if covered.contains(&node.parent_id) {
                covered.insert(node.id.clone());
            }
        }
        if covered.len() == before {
            break;
        }
    }
    let mut lengths = BTreeMap::new();
    let mut logical = 0;
    let mut files = 0;
    for node in nodes.values().filter(|n| covered.contains(&n.id)) {
        if let Some(file) = &node.file {
            logical += file.size;
            files += 1;
            let mut physical = 0;
            for &id in file.chunk_ids.as_chunks::<32>().0 {
                let len = remote.get_blob(&id)?.len() as u64;
                physical += len;
                lengths.insert(id, len);
            }
            println!(
                "file={} logical={} physical={} format={}",
                node.name, file.size, physical, file.format_version
            );
        }
    }
    println!("pinnedContentBytes={}", lengths.values().sum::<u64>());
    println!("pinnedLogicalBytes={logical}");
    println!("pinnedFiles={files}");
    println!("pinnedContentBlobs={}", lengths.len());
    Ok(())
}
