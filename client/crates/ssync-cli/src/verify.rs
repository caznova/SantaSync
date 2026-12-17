//! Server audit: cached/pinned blobs must never satisfy even one read. The public
//! Vault browsing API intentionally exposes neither hidden nodes nor file keys/IDs.
//! Stream v1 index source pointers while the Vault lock is held, opening each source
//! with the session key. This also handles conflict copies (src/op, not node ID).
//! Chunks are opened through the entry's format version: v1 frames under the file key,
//! v2 frames under the key slot the manifest names (FORMAT.md §4.1, §5.4).
use anyhow::{Context, Result, bail, ensure};
use rusqlite::Connection;
use ssync_format::{
    self as fmt, Hash, Id, LogKey, LogRecord,
    record::{FileInfo, op::Kind},
};
use ssync_net::{Remote, TransportInterrupt};
use std::collections::HashSet;

use crate::{
    state::{Settings, State},
    ui::Ui,
};

#[derive(Default)]
struct Source(Option<(u64, LogRecord)>);
impl Source {
    fn file(
        &mut self,
        db: &Connection,
        vault: &Id,
        key: &LogKey,
        seq: u64,
        op: usize,
    ) -> Result<&FileInfo> {
        if self.0.as_ref().is_none_or(|(s, _)| *s != seq) {
            let (rid, bytes): (Id, Vec<u8>) = db
                .prepare_cached("SELECT rid,payload FROM seen WHERE seq=?")?
                .query_row([seq], |r| Ok((r.get(0)?, r.get(1)?)))?;
            self.0 = Some((seq, fmt::open_record(key, vault, &rid, &bytes)?));
        }
        let (_, rec) = self.0.as_ref().context("missing file source")?;
        match rec.ops.get(op).and_then(|op| op.kind.as_ref()) {
            Some(Kind::Put(p)) => p.file.as_ref(),
            _ => None,
        }
        .context("invalid indexed file source")
    }
}

fn path(db: &Connection, mut id: Id) -> Result<String> {
    let mut parts = Vec::new();
    let mut visited = HashSet::new();
    let mut stmt = db.prepare_cached("SELECT parent,display FROM nodes WHERE id=?")?;
    while id != fmt::ROOT_ID {
        ensure!(visited.insert(id), "cycle in index");
        let (parent, name): (Id, String) = stmt.query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        parts.push(name);
        id = parent;
    }
    parts.reverse();
    Ok(format!("/{}", parts.join("/")))
}

struct Audit<'a> {
    db: &'a Connection,
    remote: &'a dyn Remote,
    stop: &'a TransportInterrupt,
    vault: Id,
    ui: &'a Ui,
    bad: HashSet<Id>,
    files: u64,
    bytes: u64,
    refs: u64,
}
impl Audit<'_> {
    fn problem(&mut self, id: Id, msg: &str) -> Result<()> {
        if self.bad.insert(id) {
            eprintln!(
                "bad\t{}\t{}",
                self.ui.field(&path(self.db, id)?),
                self.ui.field(msg)
            );
        }
        Ok(())
    }
    fn check_presence(&mut self, node: Id, blob: &Hash) -> Result<()> {
        ensure!(!self.stop.is_interrupted(), "verify interrupted");
        match self.remote.has_blob(blob) {
            Ok(true) => Ok(()),
            Ok(false) => self.problem(node, "missing blob"),
            Err(_) if self.stop.is_interrupted() => bail!("verify interrupted"),
            Err(e) => self.problem(node, &e.to_string()),
        }
    }
    fn check(&mut self, node: Id, f: &FileInfo, deep: bool) -> Result<()> {
        let mut hash = blake3::Hasher::new();
        for (idx, id) in f.chunk_ids.as_chunks::<32>().0.iter().enumerate() {
            ensure!(!self.stop.is_interrupted(), "verify interrupted");
            self.refs += 1;
            if deep {
                let result = (|| -> Result<()> {
                    let bytes = self.remote.get_blob(id)?; // Remote checks BLAKE3 against id
                    // Checks the id against the manifest, selects the slot key and
                    // dispatches on format_version; a frame of another version is refused.
                    hash.update(&fmt::blob::open_file_chunk(
                        f,
                        &self.vault,
                        idx as u64,
                        &bytes,
                    )?);
                    Ok(())
                })();
                if result.is_err() && self.stop.is_interrupted() {
                    bail!("verify interrupted");
                }
                if let Err(e) = result {
                    self.problem(node, &e.to_string())?;
                }
            } else {
                self.check_presence(node, id)?;
            }
        }
        if deep
            && !self.bad.contains(&node)
            && let Err(e) = fmt::verify_content_hash(
                hash.finalize().as_bytes(),
                f.content_hash.as_slice().try_into()?,
            )
        {
            // A bad content hash doesn't excuse an unchecked thumbnail on this file.
            self.problem(node, &e.to_string())?;
        }
        if let Some(thumb) = &f.thumb {
            ensure!(!self.stop.is_interrupted(), "verify interrupted");
            self.refs += 1;
            let id = thumb
                .blob_id
                .as_slice()
                .try_into()
                .context("invalid thumbnail ID")?;
            if deep {
                // Every version seals the thumbnail under the file key (slot 0).
                let key = f.file_key().context("invalid file key")?;
                let bytes = match self.remote.get_blob(id) {
                    Ok(bytes) => bytes,
                    Err(_) if self.stop.is_interrupted() => bail!("verify interrupted"),
                    Err(e) => return Err(e.into()),
                };
                fmt::open_thumb(&key, &bytes)?;
            } else {
                self.check_presence(node, id)?;
            }
        }
        Ok(())
    }
}

pub fn verify(s: &State, db: &Connection, cfg: &Settings, deep: bool, ui: &Ui) -> Result<()> {
    verify_with_remote(s, db, cfg, deep, || cfg.remote(), ui)
}

pub(crate) fn verify_with_remote<R: Remote>(
    s: &State,
    db: &Connection,
    cfg: &Settings,
    deep: bool,
    make_remote: impl FnOnce() -> Result<(R, std::sync::Arc<TransportInterrupt>)>,
    ui: &Ui,
) -> Result<()> {
    let sync = s.sync_now()?;
    let accepted: u64 = db.query_row("SELECT count(*) FROM seen", [], |r| r.get(0))?;
    let rejected = sync
        .head_seq
        .checked_sub(accepted)
        .context("invalid index cursor")?;
    let key = s.log_key()?;
    let (remote, stop) = make_remote()?;
    let mut audit = Audit {
        db,
        remote: &remote,
        stop: &stop,
        vault: cfg.vault_id,
        ui,
        bad: HashSet::new(),
        files: 0,
        bytes: 0,
        refs: 0,
    };
    let mut source = Source::default();
    let mut stmt = db.prepare("SELECT id,size,src,op FROM nodes WHERE kind=2 ORDER BY src,op")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        ensure!(!stop.is_interrupted(), "verify interrupted");
        let node = row.get(0)?;
        audit.files += 1;
        audit.bytes += row.get::<_, u64>(1)?;
        let result = source
            .file(db, &cfg.vault_id, &key, row.get(2)?, row.get(3)?)
            .and_then(|f| audit.check(node, f, deep));
        ensure!(!stop.is_interrupted(), "verify interrupted");
        if let Err(e) = result {
            audit.problem(node, &e.to_string())?;
        }
    }
    println!(
        "verify files={} bytes={} blob_refs={} bad_files={} rejected_records={rejected}",
        audit.files,
        audit.bytes,
        audit.refs,
        audit.bad.len()
    );
    ensure!(
        audit.bad.is_empty() && rejected == 0,
        "vault verification failed"
    );
    Ok(())
}
