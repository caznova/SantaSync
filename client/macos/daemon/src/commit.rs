//! Adapt in-memory or single-file sources to the format crate's v1 write primitives.
use crate::{
    error::{Code, invalid},
    events::{Events, progress},
    state::{Credentials, State},
};
use anyhow::Result;
use ssync_format::{
    FileKey, Id, LogRecord, NodeKind, Op, PutNode, blob::WRITER_CHUNK_SIZE as CHUNK,
    blob::writer_chunk_count, blob_id, chunk_len, random_id, record::FileInfo, seal_chunk,
    seal_record,
};
use ssync_writer::{Progress, Writer, WriterTransport};
use std::{
    fs::File,
    io::Read,
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

pub fn authenticate(c: &Credentials) -> Result<()> {
    Writer::join_with_master_key(&c.remote, &c.master, &c.id)?;
    Ok(())
}
pub fn put(id: Id, parent: Id, name: String, file: Option<FileInfo>) -> PutNode {
    PutNode {
        id: id.to_vec(),
        parent_id: parent.to_vec(),
        name,
        kind: if file.is_some() {
            NodeKind::File
        } else {
            NodeKind::Dir
        } as i32,
        mtime_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64,
        file,
        base_seq: 0,
    }
}
pub fn upload(
    c: &Credentials,
    size: u64,
    job: &str,
    read: impl FnMut(u64, usize) -> Result<Zeroizing<Vec<u8>>>,
) -> Result<FileInfo> {
    upload_chunks(c, size, read, || Ok(()), |p| progress(job, "uploading", p))
}
pub fn upload_chunks(
    c: &Credentials,
    size: u64,
    mut read: impl FnMut(u64, usize) -> Result<Zeroizing<Vec<u8>>>,
    check: impl Fn() -> Result<()>,
    mut report: impl FnMut(&Progress),
) -> Result<FileInfo> {
    let key = FileKey::generate()?;
    // A format v1 entry (FORMAT.md §5.2, §5.4), exactly as Core's own v1 writers emit it:
    // version 0 with both slot fields empty, so the encoding carries no field 8/9/10 and stays
    // byte-compatible with pre-Phase-3 readers. Every chunk opens under `file_key` (slot 0).
    // This daemon never writes v2: that needs `seal_record_v2` plus Core's delta policy.
    let mut file = FileInfo {
        format_version: 0,
        key_slots: Vec::new(),
        chunk_key_slots: Vec::new(),
        size,
        chunk_size: CHUNK,
        file_key: key.as_bytes().to_vec(),
        chunk_ids: vec![],
        content_hash: vec![],
        thumb: None,
        media: None,
     chunk_lengths: Vec::new() };
    let mut hasher = Zeroizing::new(blake3::Hasher::new());
    let start = Instant::now();
    let mut p = Progress {
        files_total: 1,
        bytes_total: size,
        ..Default::default()
    };
    for i in 0..writer_chunk_count(size, CHUNK).map_err(|_| invalid())? {
        check()?;
        let plain = read(i * u64::from(CHUNK), chunk_len(size, CHUNK, i)?)?;
        let blob = seal_chunk(&key, i, size, CHUNK, &plain)?;
        let id = blob_id(&blob);
        check()?;
        c.remote.requests().put_blob(&id, &blob)?;
        hasher.update(&plain);
        file.chunk_ids.extend(id);
        p.bytes_done += plain.len() as u64;
        p.bytes_per_second = p.bytes_done as f64 / start.elapsed().as_secs_f64().max(0.001);
        report(&p);
    }
    file.content_hash = hasher.finalize().as_bytes().to_vec();
    Ok(file)
}
// A new writer identity per session needs no plaintext counter file. Keep exact sealed bytes
// until sync confirms publication, so retrying an ambiguous append is idempotent.
pub struct Lane {
    device: Id,
    counter: u64,
}
pub struct Pending {
    node: String,
    frame: Frame,
}
pub struct Frame {
    record: Id,
    bytes: Vec<u8>,
}
impl Lane {
    pub fn new() -> Result<Self> {
        Ok(Self {
            device: random_id()?,
            counter: 0,
        })
    }
    pub fn prepare(&mut self, c: &Credentials, node: PutNode) -> Result<Pending> {
        Ok(Pending {
            node: hex::encode(&node.id),
            frame: self.frame(c, node.mtime_ms, vec![Op::put(node)])?,
        })
    }
    pub fn frame(&mut self, c: &Credentials, time: i64, ops: Vec<Op>) -> Result<Frame> {
        let counter = self.counter.checked_add(1).ok_or(Code("internal"))?;
        let id = random_id()?;
        let r = LogRecord {
            device_id: self.device.to_vec(),
            device_counter: counter,
            created_at_ms: time,
            device_name: c.device.clone(),
            ops,
        };
        // The v1 seal refuses a v2 `FileInfo` ("record: v2 writer required"); re-publishing a
        // v2 entry (rename/move) needs a v2 writer policy Core does not expose yet. Fail closed
        // with Core's own mapping of a refused seal (mutations.rs) instead of "corrupt".
        let bytes = seal_record(&c.master.log_key(), &c.id, &id, &r).map_err(|e| match e {
            ssync_format::Error::Invalid(_) | ssync_format::Error::FileTooLarge => invalid(),
            e => e.into(),
        })?;
        self.counter = counter;
        Ok(Frame { record: id, bytes })
    }
}
impl Frame {
    pub fn publish_at(
        &self,
        c: &Credentials,
        state: &State,
        events: &Events,
        head: Option<u64>,
    ) -> Result<u64> {
        let seq = c
            .remote
            .commits()
            .append_log(&self.record, &self.bytes, head)?;
        let applied = state.sync_now()?;
        if applied.head_seq < seq {
            return Err(Code("protocol").into());
        }
        events.synced(&applied);
        // The next preplanned batch is valid only at OUR append, not at a later remote head.
        Ok(seq)
    }
}
impl Pending {
    pub fn publish(&self, c: &Credentials, state: &State, events: &Events) -> Result<()> {
        self.frame.publish_at(c, state, events, None)?;
        // A wire acknowledgement alone doesn't prove that the reader applied the op.
        state.vault.get_node(self.node.clone())?;
        Ok(())
    }
}

pub fn single(
    state: &State,
    c: &Credentials,
    path: &Path,
    to: &str,
    job: &str,
    events: &Events,
) -> Result<u64> {
    if !to.starts_with('/') || path.canonicalize()?.starts_with(&state.dir) {
        return Err(invalid());
    }
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )?;
    let mut f = File::from(fd);
    let before = f.metadata()?;
    if !before.is_file() {
        return Err(invalid());
    }
    let name = ssync_format::normalize_name(
        path.file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?,
    )
    .map_err(|_| invalid())?;
    authenticate(c)?;
    events.synced(&state.sync_now()?);
    let mut lane = Lane::new()?;
    let mut parent = ssync_format::ROOT_ID;
    let mut dirs = 0;
    for part in to.split('/').filter(|s| !s.is_empty()) {
        let part = ssync_format::normalize_name(part).map_err(|_| invalid())?;
        let found = state.vault.lookup_children(&hex::encode(parent), &part)?;
        parent = match found.as_slice() {
            [] => {
                let id = random_id()?;
                lane.prepare(c, put(id, parent, part, None))?
                    .publish(c, state, events)?;
                dirs += 1;
                id
            }
            [n] if n.kind == ssync_core::NodeKind::Dir => hex::decode(&n.id)?
                .try_into()
                .map_err(|_| Code("corrupt"))?,
            _ => return Err(invalid()),
        };
    }
    let file = upload(c, before.len(), job, |_, len| {
        let mut b = Zeroizing::new(vec![0; len]);
        f.read_exact(&mut b)?;
        Ok(b)
    })?;
    let after = f.metadata()?;
    if after.len() != before.len() || after.modified()? != before.modified()? {
        return Err(Code("cancelled").into());
    }
    progress(
        job,
        "committing",
        &Progress {
            files_total: 1,
            bytes_total: file.size,
            bytes_done: file.size,
            ..Default::default()
        },
    );
    lane.prepare(c, put(random_id()?, parent, name, Some(file)))?
        .publish(c, state, events)?;
    Ok(dirs)
}
