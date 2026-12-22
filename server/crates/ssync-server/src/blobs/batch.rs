//! Batch staging is private until every wire digest and required disk read-back passes.
use super::*;

pub(crate) const MAX_BATCH: u64 = 64 << 20;
pub(crate) const MAX_FRAMES: usize = 1024;
/// Global cross-request cap on in-memory staged batch micro-frames.
/// Any micro-frame that exceeds this cap transparently falls back to on-disk
/// staging (already covered by the upload disk/inode reservation).
pub(crate) const BATCH_MEMORY_CAP: u64 = 8 << 20;
/// Write buffer in front of a batch's spill file: at most this many bytes of
/// overflowed micro frames wait in memory per request before one positional
/// write. It is outside the global cap but bounded by it in kind: one buffer
/// per admitted batch upload, never more than a slab.
const SPILL_BYTES: usize = SLAB_BYTES;
/// Slab chunk size (> glibc's 128 KiB mmap threshold so freed slabs return
/// directly to the OS instead of fragmenting per-thread malloc arenas).
const SLAB_BYTES: usize = 256 * 1024;

/// One slab of staged micro frames, frozen and shared by every frame it
/// holds. The leases of those frames belong to the slab, not to the frames:
/// they are released only when the last frame's slice is dropped, so the
/// global cap tracks the bytes actually resident. A frame dropped early (a
/// duplicate inside the batch) keeps its bytes in the slab until then, and
/// so keeps its lease; a frame consumed by publication takes nothing with
/// it while other frames of its slab remain.
pub(crate) struct Slab {
    pub(super) bytes: Vec<u8>,
    pub(super) leases: Vec<MemoryLease>,
}

#[derive(Clone)]
pub(crate) struct BatchMemory {
    used: Arc<std::sync::atomic::AtomicU64>,
    cap: u64,
}

impl Default for BatchMemory {
    fn default() -> Self {
        Self::with_cap(BATCH_MEMORY_CAP)
    }
}

impl BatchMemory {
    pub(crate) fn with_cap(cap: u64) -> Self {
        Self {
            used: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            cap,
        }
    }

    pub(crate) fn try_reserve(&self, bytes: u64) -> Option<MemoryLease> {
        let mut current = self.used.load(Ordering::Relaxed);
        loop {
            let next = current.checked_add(bytes)?;
            if next > self.cap {
                return None;
            }
            match self.used.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Some(MemoryLease {
                        used: self.used.clone(),
                        bytes,
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn used(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }
}

pub(crate) struct MemoryLease {
    used: Arc<std::sync::atomic::AtomicU64>,
    bytes: u64,
}

impl Drop for MemoryLease {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

pub(crate) struct Staged {
    uploads: Vec<(UploadSource, Id, u64)>,
    pub(crate) frames: u32,
    reservation: Arc<crate::space::Reservation>,
}

impl Staged {
    pub(crate) fn sizes(&self) -> Vec<(Id, u64)> {
        self.uploads
            .iter()
            .map(|(_, id, len)| (*id, *len))
            .collect()
    }

    /// Uploads the batch will publish: every distinct, verified frame.
    #[cfg(test)]
    pub(crate) fn uploads(&self) -> usize {
        self.uploads.len()
    }

    #[cfg(test)]
    pub(super) fn sources(&self) -> impl Iterator<Item = &UploadSource> {
        self.uploads.iter().map(|(source, _, _)| source)
    }

    #[cfg(test)]
    pub(super) fn entries(&self) -> impl Iterator<Item = (&UploadSource, Id)> {
        self.uploads.iter().map(|(source, id, _)| (source, *id))
    }
}

enum FrameStage {
    Memory { slab_idx: usize, start: usize },
    Spill { start: u64 },
    Disk(Arc<UploadTemp>),
}

enum PendingSource {
    Memory {
        slab_idx: usize,
        range: std::ops::Range<usize>,
    },
    Spill {
        offset: u64,
    },
    Disk(TempPath, Version),
}

/// Disk staging for the micro frames of ONE batch that did not fit under the
/// global memory cap: a single unlinked scratch file the frames are appended
/// to, instead of one named temp file (create, link, unlink, reopen) per
/// frame. With eight concurrent 1024-frame batches three quarters of all
/// frames overflow the cap, and those per-frame namespace operations, not
/// hashing or pack writes, dominated ingest. The file has no name, so
/// nothing can replace it between staging and publication and a killed
/// process leaves nothing in `tmp`. Its bytes are not trusted: the pack
/// append re-hashes every payload it reads from here against the frame id
/// (already matched against the wire digest) and reads the installed record
/// back before any acknowledgement.
struct Spill {
    file: Arc<File>,
    buf: Vec<u8>,
    flushed: u64,
    reservation: Arc<crate::space::Reservation>,
    dir: Arc<Directory>,
}

impl Spill {
    async fn create(
        dir: Arc<Directory>,
        reservation: Arc<crate::space::Reservation>,
    ) -> Result<Self> {
        crate::storage_job(move || -> io::Result<Self> {
            // As for named staging: require the unlink to succeed before any
            // payload is written (e.g. an append-only tmp refuses here).
            let (file, path) = dir.temp_file()?.into_parts();
            path.close()?;
            Ok(Self {
                file: Arc::new(file),
                buf: Vec::with_capacity(SPILL_BYTES),
                flushed: 0,
                reservation,
                dir,
            })
        })
        .await
        .map_err(|_| Error::Internal)?
        .map_err(Into::into)
    }

    fn end(&self) -> u64 {
        self.flushed + self.buf.len() as u64
    }

    async fn write(&mut self, part: &[u8]) -> Result<()> {
        if self.buf.len() + part.len() > SPILL_BYTES {
            self.flush().await?;
        }
        self.buf.extend_from_slice(part);
        Ok(())
    }

    async fn flush(&mut self) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        use std::os::unix::fs::FileExt as _;
        let mut bytes = std::mem::take(&mut self.buf);
        let length = bytes.len() as u64;
        let offset = self.flushed;
        // A cancelled body cannot release the space or LOCK during an
        // in-flight write. Drop the file clone before releasing those guards.
        let held = (
            self.file.clone(),
            self.reservation.clone(),
            self.dir.clone(),
        );
        self.buf = crate::storage_job(move || -> io::Result<Vec<u8>> {
            held.0.write_all_at(&bytes, offset)?;
            drop(held);
            bytes.clear();
            Ok(bytes)
        })
        .await
        .map_err(|_| Error::Internal)??;
        self.flushed += length;
        Ok(())
    }
}

#[derive(serde::Serialize)]
pub(crate) struct BatchResult {
    pub(crate) created: u32,
    pub(crate) existing: u32,
    pub(crate) bytes_stored: u64,
}

impl Blobs {
    pub async fn stage_batch(self: &Arc<Self>, declared: u64, body: Body) -> Result<Staged> {
        if declared > MAX_BATCH {
            return Err(Error::TooLarge);
        }
        // A malformed final frame can have a complete header but no payload.
        let stages = ((declared + 1) / 37).min(MAX_FRAMES as u64);
        let loose = (declared / (36 + crate::packfile::MICRO_BLOB)).min(stages);
        let reservation = self
            .reserve_upload(crate::space::UploadBudget {
                body: declared,
                stages,
                loose,
                records: stages,
                pack_payload: declared.min(stages * (crate::packfile::MICRO_BLOB - 1)),
            })
            .await?;
        let mut stream = body.into_data_stream();
        let mut header = Vec::with_capacity(36);
        let mut current: Option<(FrameStage, Id, u64, u64, blake3::Hasher)> = None;
        let mut slabs: Vec<Slab> = Vec::new();
        let mut spill: Option<Spill> = None;
        let mut pending: Vec<(PendingSource, Id, u64)> = Vec::new();
        let mut seen = HashSet::new();
        let mut received = 0u64;
        let mut frames = 0;
        let mut framed_bytes = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| Error::Bad("Incomplete batch"))?;
            received = received
                .checked_add(chunk.len() as u64)
                .ok_or(Error::TooLarge)?;
            if received > declared {
                return Err(Error::Bad("Content-Length mismatch"));
            }
            let mut bytes = chunk;
            while !bytes.is_empty() {
                if current.is_none() {
                    let n = (36 - header.len()).min(bytes.len());
                    header.extend_from_slice(&bytes.split_to(n));
                    if header.len() != 36 {
                        continue;
                    }
                    if frames == MAX_FRAMES {
                        return Err(Error::TooLarge);
                    }
                    frames += 1;
                    let id: Id = header[..32].try_into().expect("frame id");
                    let length =
                        u32::from_be_bytes(header[32..].try_into().expect("frame length")) as u64;
                    if !(1..=MAX).contains(&length) {
                        return Err(Error::Bad("Invalid frame length"));
                    }
                    framed_bytes += 36 + length;
                    if framed_bytes > declared {
                        return Err(Error::Bad("Incomplete batch framing"));
                    }
                    // Micro frames stage into globally bounded 256 KiB slabs;
                    // when the global cap is full, seamlessly fall back to this
                    // batch's one spill file (already covered by the upload
                    // reservation).
                    // Never retain network chunks or pre-allocate `declared`.
                    let stage = if length < crate::packfile::MICRO_BLOB {
                        if let Some(lease) = self.batch_memory.try_reserve(length) {
                            let len_usize = length as usize;
                            let need_new = slabs
                                .last()
                                .is_none_or(|s| s.bytes.len() + len_usize > SLAB_BYTES);
                            if need_new {
                                slabs.push(Slab {
                                    bytes: Vec::new(),
                                    leases: Vec::new(),
                                });
                            }
                            let slab_idx = slabs.len() - 1;
                            // The lease lives with the slab's bytes, for as long.
                            let slab = &mut slabs[slab_idx];
                            let start = slab.bytes.len();
                            slab.leases.push(lease);
                            FrameStage::Memory { slab_idx, start }
                        } else {
                            if spill.is_none() {
                                spill = Some(
                                    Spill::create(self.dir.clone(), reservation.clone()).await?,
                                );
                            }
                            FrameStage::Spill {
                                start: spill.as_ref().expect("spill").end(),
                            }
                        }
                    } else {
                        FrameStage::Disk(self.upload_temp(reservation.clone()).await?)
                    };
                    current = Some((stage, id, length, 0, blake3::Hasher::new()));
                    header.clear();
                }
                let (stage, _, length, written, hash) = current.as_mut().expect("frame");
                let n = (*length - *written).min(bytes.len() as u64) as usize;
                let part = bytes.split_to(n);
                hash.update(&part);
                if n != 0 {
                    match stage {
                        FrameStage::Memory { slab_idx, .. } => {
                            slabs[*slab_idx].bytes.extend_from_slice(&part);
                        }
                        FrameStage::Spill { .. } => {
                            spill.as_mut().expect("spill").write(&part).await?
                        }
                        FrameStage::Disk(stage) => stage.write(part).await?,
                    }
                }
                *written += n as u64;
                if written == length {
                    let (stage, id, length, _, hash) = current.take().expect("complete");
                    if hash.finalize().as_bytes() != &id {
                        return Err(Error::HashMismatch);
                    }
                    let source = match stage {
                        FrameStage::Memory { slab_idx, start } => PendingSource::Memory {
                            slab_idx,
                            range: start..(start + length as usize),
                        },
                        FrameStage::Spill { start } => PendingSource::Spill { offset: start },
                        FrameStage::Disk(stage) => {
                            let (tmp, version, _stage_guard) = stage.finish(id, length).await?;
                            PendingSource::Disk(tmp, version)
                        }
                    };
                    // A duplicate is verified like every frame and dropped
                    // here; its bytes and lease stay with the slab until the
                    // slab's last frame is consumed, so they keep counting.
                    if seen.insert(id) {
                        pending.push((source, id, length));
                    }
                }
            }
        }
        if received != declared || frames == 0 || current.is_some() || !header.is_empty() {
            return Err(Error::Bad("Incomplete batch framing"));
        }
        let spilled = match spill {
            Some(mut spill) => {
                spill.flush().await?;
                Some(spill.file)
            }
            None => None,
        };
        let frozen: Vec<Arc<Slab>> = slabs.into_iter().map(Arc::new).collect();
        let uploads = pending
            .into_iter()
            .map(|(source, id, length)| {
                let source = match source {
                    PendingSource::Memory { slab_idx, range } => {
                        UploadSource::Memory(MemorySlice {
                            slab: frozen[slab_idx].clone(),
                            range,
                        })
                    }
                    PendingSource::Spill { offset } => UploadSource::Spill(SpillSlice {
                        file: spilled.clone().expect("spill file"),
                        offset,
                        length,
                    }),
                    PendingSource::Disk(tmp, version) => UploadSource::Disk(tmp, version),
                };
                (source, id, length)
            })
            .collect();
        Ok(Staged {
            uploads,
            frames: frames as u32,
            reservation,
        })
    }

    /// One group commit for the whole batch, as the frozen contract requires:
    /// every leaf is prepared under its own shard lock (appends and renames,
    /// nothing indexed), then one covering fence runs, then every leaf is
    /// finished under its shard lock again. Duplicates are removed only AFTER
    /// all input occurrences were verified. The caller detaches this commit on
    /// cancellation, retaining directory, reservation and upload permits.
    pub fn commit_batch(
        &self,
        staged: Staged,
        identity: crate::auth::Identity,
    ) -> Result<BatchResult> {
        let _entered = identity.try_enter().ok_or(Error::Unauthorized)?;
        let reservation = staged.reservation;
        let has_micro = staged
            .uploads
            .iter()
            .any(|(_, _, length)| *length < crate::packfile::MICRO_BLOB);
        if has_micro {
            // Validate the pack write namespace once before Phase 1 so any
            // tampered/bind-mounted namespace fails before writing a byte;
            // the covering fence revalidates again before syncing/committing.
            self.packs
                .validate_write_namespace_ready()
                .map_err(|e| Error::Io(e.kind()))?;
        }
        let mut leaves = std::collections::BTreeMap::<u16, Vec<Upload>>::new();
        let mut replies = Vec::new();
        for (source, id, length) in staged.uploads {
            let (reply, rx) = tokio::sync::oneshot::channel();
            leaves
                .entry(u16::from_be_bytes([id[0], id[1]]))
                .or_default()
                .push(Upload {
                    source,
                    id,
                    length,
                    lease: identity.clone(),
                    reply,
                    repair: false,
                    reservation: Some(reservation.clone()),
                    #[cfg(feature = "s1-overlap-diag")]
                    put_id: 0,
                    #[cfg(feature = "s1-overlap-diag")]
                    enqueued_ns: 0,
                });
            replies.push((rx, length));
        }
        // Phase 1: prepare. Shard locks are taken one at a time in ascending
        // order and released, so no reader of any shard waits on the fence.
        let mut groups = Vec::with_capacity(leaves.len());
        for (leaf, uploads) in leaves {
            let mut index = self.shards[(leaf >> 8) as usize]
                .index
                .write()
                .map_err(|_| Error::Internal)?;
            let mut group = self.prepare_group(&mut index, uploads, false);
            group.leaf_id = leaf;
            groups.push(group);
        }
        // Phase 2: one fence for the whole batch, whatever its leaf count.
        if groups.iter().any(|group| !group.ready.is_empty()) {
            let fence = self.fence(&groups);
            // Phase 3: index and reply, leaf by leaf, each under its lock.
            for (group, loose) in groups.into_iter().zip(fence.loose) {
                if group.ready.is_empty() {
                    continue;
                }
                let mut index = self.shards[(group.leaf_id >> 8) as usize]
                    .index
                    .write()
                    .map_err(|_| Error::Internal)?;
                for item in group.ready {
                    self.finish(&mut index, item, &loose, &fence.pack);
                }
            }
            if has_micro && fence.pack.is_ok() {
                self.request_reclaim();
            }
        }
        let mut result = BatchResult {
            created: 0,
            existing: 0,
            bytes_stored: 0,
        };
        for (rx, length) in replies {
            if rx.blocking_recv().map_err(|_| Error::Internal)?? {
                result.created += 1;
                result.bytes_stored += length;
            }
        }
        result.existing = staged.frames - result.created;
        Ok(result)
    }
}

#[cfg(test)]
pub(super) fn stage_sync_point() -> io::Result<()> {
    STAGE_SYNC_HOOK
        .with(|hook| hook.borrow().as_ref().and_then(|f| f()))
        .unwrap_or(Ok(()))
}

#[cfg(test)]
type StageSyncHook = Box<dyn Fn() -> Option<io::Result<()>> + Send>;

#[cfg(test)]
thread_local! {
    static STAGE_SYNC_HOOK: std::cell::RefCell<Option<StageSyncHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct StageSyncGuard;

#[cfg(test)]
impl Drop for StageSyncGuard {
    fn drop(&mut self) {
        STAGE_SYNC_HOOK.with(|hook| *hook.borrow_mut() = None);
    }
}

#[cfg(test)]
pub(crate) fn install_stage_sync_hook(hook: StageSyncHook) -> StageSyncGuard {
    STAGE_SYNC_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    StageSyncGuard
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_memory_cap_enforces_bound_and_releases_on_drop() {
        let budget = BatchMemory::with_cap(1024);
        let a = budget.try_reserve(600).unwrap();
        assert_eq!(budget.used(), 600);
        assert!(budget.try_reserve(500).is_none());
        let b = budget.try_reserve(424).unwrap();
        assert_eq!(budget.used(), 1024);
        assert!(budget.try_reserve(1).is_none());
        drop(a);
        assert_eq!(budget.used(), 424);
        let c = budget.try_reserve(600).unwrap();
        assert_eq!(budget.used(), 1024);
        drop(b);
        drop(c);
        assert_eq!(budget.used(), 0);
    }

    /// The cap counts bytes, not waiting frames: a slice consumed while its
    /// slab is still shared releases nothing, and the last slice of a slab
    /// releases every byte the slab holds, including a dropped duplicate's.
    #[test]
    fn slab_leases_last_as_long_as_any_of_its_slices() {
        let budget = BatchMemory::with_cap(1024);
        let slab = Arc::new(Slab {
            bytes: vec![0; 900],
            leases: vec![
                budget.try_reserve(600).unwrap(),
                budget.try_reserve(300).unwrap(),
            ],
        });
        let first = MemorySlice {
            slab: slab.clone(),
            range: 0..600,
        };
        let second = MemorySlice {
            slab: slab.clone(),
            range: 600..900,
        };
        drop(slab);
        drop(first);
        assert_eq!(
            budget.used(),
            900,
            "a consumed frame frees nothing while its slab is shared"
        );
        drop(second);
        assert_eq!(budget.used(), 0, "the last slice releases the whole slab");
    }
}
