use super::*;
use image::{DynamicImage, ImageDecoder, ImageReader, codecs::jpeg::JpegEncoder};
use ssync_format::{
    self as fmt, FileKey, Id, Op, PutNode,
    blob::WRITER_CHUNK_SIZE as CHUNK,
    record::{FileInfo, Media, Thumb},
};
use std::sync::atomic::{AtomicBool, Ordering};
pub(crate) mod writer;
pub use writer::WriterOptions;

/// Random access to an immutable source for the duration of the call (e.g. an Android SAF handle).
#[allow(clippy::len_without_is_empty)]
pub trait ByteSource: Send + Sync {
    fn len(&self) -> Result<u64>;
    fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>>;
}
pub trait TransferProgress: Send + Sync {
    fn on_progress(&self, bytes_done: u64, total_bytes: u64);
}
#[derive(Default)]
pub struct CancelToken(
    AtomicBool,
    Mutex<Vec<std::sync::Weak<ssync_net::TransportInterrupt>>>,
    std::sync::Condvar,
);
impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }
    /// Sticky. Returns only after every registered transport is interrupted
    /// and any in-flight [`CancelToken::fenced`] section has finished: once
    /// `cancel` returns, no fenced mutation can start or still be running.
    /// The flag is published before waiting, so a long fenced section that
    /// polls [`CancelToken::is_cancelled`] can abandon (and roll back) its
    /// work instead of making `cancel` wait for all of it.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
        let mut active = self.active();
        for stop in active.drain(..).filter_map(|stop| stop.upgrade()) {
            stop.interrupt();
        }
        self.2.notify_all();
    }
    /// Run a short local mutation that must not happen after cancellation.
    /// The check and the mutation are atomic with respect to [`cancel`]: a
    /// concurrent `cancel` waits for the section (bounded local work only)
    /// and every later section is refused.
    ///
    /// [`cancel`]: CancelToken::cancel
    pub(crate) fn fenced<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let _active = self.active();
        self.check()?;
        f()
    }
    /// Sleep up to `limit`, waking at once on cancellation. Cancelled is an
    /// error, so a retry backoff never outlives its caller's cancellation.
    pub(crate) fn sleep(&self, limit: std::time::Duration) -> Result<()> {
        let end = std::time::Instant::now() + limit;
        let mut active = self.active();
        loop {
            self.check()?;
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            active = self
                .2
                .wait_timeout(active, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
    pub fn register(&self, stop: &Arc<ssync_net::TransportInterrupt>) -> Result<()> {
        let mut active = self.active();
        self.check()?;
        active.retain(|s| s.strong_count() != 0);
        active.push(Arc::downgrade(stop));
        Ok(())
    }
    /// A panicking fenced section must not make `cancel` itself panic.
    fn active(
        &self,
    ) -> std::sync::MutexGuard<'_, Vec<std::sync::Weak<ssync_net::TransportInterrupt>>> {
        self.1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    pub(super) fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(SsyncError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// The session owns the FK, including while a caller is blocked in SAF, progress or HTTP. Lock
/// drops it without waiting for any of those callbacks. A local lease spans only crypto work.
struct Upload<'a> {
    vault: &'a Vault,
    request: &'a Request,
    cancel: &'a CancelToken,
    slot: Id,
}
impl Drop for Upload<'_> {
    fn drop(&mut self) {
        if let Ok(mut g) = self.vault.matching_session(&self.request.session) {
            g.upload_keys.remove(&self.slot);
        }
    }
}
impl Upload<'_> {
    fn check(&self) -> Result<()> {
        self.vault.resume(self.request).map(drop)?;
        self.cancel.check()
    }
    fn key(&self) -> Result<query::Live<FileKey>> {
        let g = self.vault.resume(self.request)?;
        let key = g.upload_keys.get(&self.slot).ok_or(SsyncError::Locked)?;
        Ok(g.queries.track(FileKey::from_bytes(key.as_bytes())))
    }
    fn put(&self, sealed: Vec<u8>) -> Result<fmt::Hash> {
        let id = fmt::blob_id(&sealed);
        for attempt in 0..3 {
            crate::policy::wait_upload_admission(self.vault, self.request, self.cancel)?;
            self.vault.admit_transfer(self.request)?;
            self.vault.limits.upload.charge(sealed.len() as u64, || {
                self.check()?;
                self.vault.admit_transfer(self.request)
            })?;
            self.check()?;
            crate::policy::wait_upload_admission(self.vault, self.request, self.cancel)?;
            self.vault.admit_transfer(self.request)?;
            let reply = self.request.remote.put_blob(&id, &sealed);
            self.check()?;
            match reply {
                Err(RemoteError::Network(_)) if attempt < 2 => continue,
                other => {
                    other?;
                    return Ok(id);
                }
            }
        }
        unreachable!()
    }
    fn chunk(
        &self,
        source: &dyn ByteSource,
        offset: u64,
        len: usize,
    ) -> Result<Zeroizing<Vec<u8>>> {
        self.check()?;
        let mut bytes = Zeroizing::new(source.read(offset, len as u32)?);
        if bytes.is_empty() || bytes.len() > len {
            return Err(source_changed());
        }
        while bytes.len() < len {
            self.check()?;
            let left = len - bytes.len();
            let part = Zeroizing::new(source.read(offset + bytes.len() as u64, left as u32)?);
            if part.is_empty() || part.len() > left {
                return Err(source_changed());
            }
            bytes.extend_from_slice(&part);
        }
        self.check()?;
        Ok(bytes)
    }
}
fn source_changed() -> SsyncError {
    SsyncError::InvalidArgument("upload source length changed".into())
}

// The image WebP adapter does not limit EXIF allocations. Check declared RIFF ranges
// (and animation frame subchunks) against the actual bounded input before decoding.
fn valid_webp_chunks(mut chunks: &[u8], frame: bool) -> Option<()> {
    while !chunks.is_empty() {
        let tag = chunks.get(..4)?;
        let len = u32::from_le_bytes(chunks.get(4..8)?.try_into().ok()?) as usize;
        let end = 8usize.checked_add(len)?;
        let body = chunks.get(8..end)?;
        if tag == b"ANMF" {
            if frame {
                return None;
            }
            valid_webp_chunks(body.get(16..)?, true)?;
        }
        chunks = chunks.get(end.checked_add(len % 2)?..)?;
    }
    Some(())
}

/// Best effort, bounded decode. Re-encode even a supplied JPEG: strip metadata, apply EXIF
/// orientation and emit a baseline JPEG no larger than FORMAT section 4.2 permits.
pub fn thumbnail(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    if bytes.len() > CHUNK as usize {
        return None;
    }
    let mut reader = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    if reader.format() == Some(image::ImageFormat::WebP) {
        let len = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
        if bytes.len().checked_sub(8) != Some(len) {
            return None;
        }
        valid_webp_chunks(bytes.get(12..)?, false)?;
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(16 << 20);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    if decoder.total_bytes() > 16 << 20 {
        return None;
    }
    let orientation = decoder.orientation().ok()?;
    let mut img = DynamicImage::from_decoder(decoder).ok()?;
    if img.width().max(img.height()) > 512 {
        img = img.thumbnail(512, 512);
    }
    img.apply_orientation(orientation);
    let rgb = img.into_rgb8();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 82)
        .encode_image(&rgb)
        .ok()?;
    (jpeg.len() <= fmt::blob::MAX_THUMB_BYTES).then_some((jpeg, rgb.width(), rgb.height()))
}
pub(super) fn available_name(name: &str, n: u64) -> String {
    let (stem, ext) = name.split_at(name.rfind('.').filter(|&i| i > 0).unwrap_or(name.len()));
    let suffix = format!(" ({n})");
    let budget = fmt::name::MAX_NAME_BYTES - suffix.len();
    let prefix = |s: &str, limit: usize| {
        s.char_indices()
            .find(|(i, c)| i + c.len_utf8() > limit)
            .map_or(s.len(), |(i, _)| i)
    };
    let ext = &ext[..prefix(ext, budget)];
    format!("{}{suffix}{ext}", &stem[..prefix(stem, budget - ext.len())])
}

pub(super) struct UploadBase<'a> {
    pub node: Option<(Id, u64)>,
    pub hash: fmt::Hash,
    pub new_id: Option<Id>,
    pub scope: (Id, &'a str),
    pub validate: &'a (dyn Fn() -> Result<()> + Sync),
}

impl Vault {
    pub fn upload_stream(
        &self,
        req: UploadRequest,
        source: &dyn ByteSource,
        progress: &dyn TransferProgress,
        cancel: &CancelToken,
    ) -> Result<UploadResult> {
        let mut request = self.unlocked()?.request()?;
        let stop = Arc::new(ssync_net::TransportInterrupt::new());
        cancel.register(&stop)?;
        self.resume(&request)?.transfers.0.register(&stop)?;
        if let Some(remote) = request.remote.disposable(stop) {
            request.remote = remote;
        }
        self.upload_at(&request, req, source, progress, cancel, None)
    }

    pub(super) fn upload_at(
        &self,
        request: &Request,
        mut req: UploadRequest,
        source: &dyn ByteSource,
        progress: &dyn TransferProgress,
        cancel: &CancelToken,
        base: Option<UploadBase<'_>>,
    ) -> Result<UploadResult> {
        cancel.check()?;
        let parent = browse::parse(&req.parent_id)?;
        let name = preflight::normalize(&req.name)?;
        preflight::check_not_reserved(parent, &name)?;
        let options = self.upload_writer_options(request)?;
        let cdc_pref = self.upload_cdc_enabled(request)?;
        self.admit_transfer(request)?;
        let (chunk_size, count) = self.upload_geometry(request, req.size, || {
            cancel.check()?;
            self.admit_transfer(request)
        })?;
        let framed = chunk_size > fmt::blob::WRITER_CHUNK_SIZE_8M;
        let use_cdc = options.delta
            && cdc_pref
            && req.size >= fmt::delta::MIN_DELTA_FILE_SIZE;
        let cdc_params = if use_cdc {
            Some(
                fmt::cdc::CdcParams::for_max_chunk(req.size, chunk_size, framed)
                    .map_err(|e| SsyncError::InvalidArgument(e.to_string()))?,
            )
        } else {
            None
        };
        let vault_id = *self.resume(request)?.header()?.vault_id();
        self.sync_checked(request, &|| cancel.check())?;
        cancel.check()?;
        let existing = self.query_for(request, |db, _| {
            browse::require(db, &parent, NodeKind::Dir)?;
            Ok(preflight::exact_children(db, parent, &name, 1)?.pop())
        })?;
        if let Some(existing) = &existing {
            drop(self.resume(request)?);
            if req.conflict_policy == ConflictPolicy::Skip {
                return Ok(UploadResult {
                    status: UploadStatus::Skipped,
                    node: existing.clone(),
                });
            }
            if existing.kind != NodeKind::File {
                return Err(SsyncError::Conflict(
                    "file and directory names collide".into(),
                ));
            }
        }
        let keep_fingerprints = options.delta && req.size >= fmt::delta::MIN_DELTA_FILE_SIZE;
        let candidate = match existing {
            // Supplied previews use the fresh slot-0 key; keep them by publishing a full version.
            Some(n)
                if keep_fingerprints
                    && req.thumb.is_none()
                    && req.conflict_policy == ConflictPolicy::Overwrite =>
            {
                self.upload_delta_candidate(
                    request,
                    browse::parse(&n.id)?,
                    req.size,
                    chunk_size,
                    cdc_params.is_some(),
                )?
            }
            _ => None,
        };
        let slot = match base.as_ref().and_then(|b| b.new_id) {
            Some(id) => id,
            None => fmt::random_id()?,
        };
        self.resume(request)?
            .upload_keys
            .insert(slot, FileKey::generate()?);
        let upload = Upload {
            vault: self,
            request,
            cancel,
            slot,
        };
        upload.check()?;
        if source.len()? != req.size {
            return Err(source_changed());
        }
        upload.check()?;
        progress.on_progress(0, req.size);
        upload.check()?;
        // Only a viable delta needs a pre-pass. Full uploads fingerprint while they seal.
        let pre_scanned = candidate.is_some();
        let mut fingerprints =
            Vec::with_capacity(if keep_fingerprints { count as usize } else { 0 });
        let mut chunk_lengths = Vec::new();
        let delta = if let Some(candidate) = candidate {
            let mut hash = Zeroizing::new(blake3::Hasher::new());
            if let Some(cdc) = cdc_params {
                let mut buf = Zeroizing::new(Vec::with_capacity(cdc.max_size as usize));
                let mut read_pos = 0u64;
                while read_pos < req.size || !buf.is_empty() {
                    let want = (cdc.max_size as usize)
                        .saturating_sub(buf.len())
                        .min((req.size - read_pos) as usize);
                    if want > 0 {
                        let part = upload.chunk(source, read_pos, want)?;
                        read_pos += part.len() as u64;
                        buf.extend_from_slice(&part);
                    }
                    let cut = cdc.cut_chunk(&buf, read_pos == req.size);
                    hash.update(&buf[..cut]);
                    chunk_lengths.push(cut as u32);
                    fingerprints.push(fmt::delta::chunk_fingerprint(&buf[..cut]));
                    buf.drain(..cut);
                }
                candidate.plan_cdc(
                    req.size,
                    chunk_size,
                    *hash.finalize().as_bytes(),
                    &chunk_lengths,
                    &fingerprints,
                )
            } else {
                for i in 0..count {
                    let len = fmt::blob::chunk_len_for_version(req.size, chunk_size, i, 2)?;
                    let bytes = upload.chunk(source, i * u64::from(chunk_size), len)?;
                    hash.update(&bytes);
                    fingerprints.push(fmt::delta::chunk_fingerprint(&bytes));
                }
                candidate.plan(
                    req.size,
                    chunk_size,
                    *hash.finalize().as_bytes(),
                    &fingerprints,
                )
            }
        } else {
            None
        };
        let mut hash = Zeroizing::new(blake3::Hasher::new());
        let mut chunk_ids = Vec::with_capacity(count as usize * 32);
        let provided = req.thumb.take();
        let mut preview = provided.as_deref().and_then(thumbnail);
        let auto = provided.is_none() && cdc_params.is_none() && count == 1;
        drop(provided);
        let mut offset = 0u64;
        if let Some(cdc) = cdc_params {
            let mut buf = Zeroizing::new(Vec::with_capacity(cdc.max_size as usize));
            let mut read_pos = 0u64;
            let mut i = 0usize;
            while read_pos < req.size || !buf.is_empty() {
                let want = (cdc.max_size as usize)
                    .saturating_sub(buf.len())
                    .min((req.size - read_pos) as usize);
                if want > 0 {
                    let part = upload.chunk(source, read_pos, want)?;
                    read_pos += part.len() as u64;
                    buf.extend_from_slice(&part);
                }
                let len = if pre_scanned {
                    let Some(&expected_len) = chunk_lengths.get(i) else {
                        return Err(SsyncError::InvalidArgument(
                            "upload source content changed".into(),
                        ));
                    };
                    if buf.len() < expected_len as usize {
                        return Err(SsyncError::InvalidArgument(
                            "upload source content changed".into(),
                        ));
                    }
                    expected_len as usize
                } else {
                    let cut = cdc.cut_chunk(&buf, read_pos == req.size);
                    chunk_lengths.push(cut as u32);
                    cut
                };
                let bytes = Zeroizing::new(buf[..len].to_vec());
                buf.drain(..len);
                hash.update(&bytes);
                if keep_fingerprints {
                    let fingerprint = fmt::delta::chunk_fingerprint(&bytes);
                    if pre_scanned {
                        if fingerprint != fingerprints[i] {
                            return Err(SsyncError::InvalidArgument(
                                "upload source content changed".into(),
                            ));
                        }
                    } else {
                        fingerprints.push(fingerprint);
                    }
                }
                if let Some(id) = delta.as_ref().and_then(|p| p.ids.get(i).copied().flatten()) {
                    chunk_ids.extend_from_slice(&id);
                } else {
                    let compress = options.compression
                        && fmt::blob::is_likely_compressible(Some(&name), Some(&req.mime), &bytes);
                    let sealed = fmt::blob::seal_chunk_v2(
                        &*upload.key()?,
                        &vault_id,
                        chunk_size,
                        &bytes,
                        compress,
                    )?;
                    drop(bytes);
                    let id = upload.put(sealed)?;
                    chunk_ids.extend_from_slice(&id);
                }
                offset += len as u64;
                i += 1;
                progress.on_progress(offset, req.size);
                upload.check()?;
            }
            if pre_scanned && i != chunk_lengths.len() {
                return Err(SsyncError::InvalidArgument(
                    "upload source content changed".into(),
                ));
            }
        } else {
            for i in 0..count {
                let len = fmt::blob::chunk_len_for_version(req.size, chunk_size, i, 2)?;
                let bytes = upload.chunk(source, offset, len)?;
                hash.update(&bytes);
                if auto {
                    preview = thumbnail(&bytes);
                }
                if keep_fingerprints {
                    let fingerprint = fmt::delta::chunk_fingerprint(&bytes);
                    if pre_scanned {
                        if fingerprint != fingerprints[i as usize] {
                            return Err(SsyncError::InvalidArgument(
                                "upload source content changed".into(),
                            ));
                        }
                    } else {
                        fingerprints.push(fingerprint);
                    }
                }
                if let Some(id) = delta.as_ref().and_then(|p| p.ids[i as usize]) {
                    chunk_ids.extend_from_slice(&id);
                } else {
                    let compress = options.compression
                        && fmt::blob::is_likely_compressible(Some(&name), Some(&req.mime), &bytes);
                    let sealed = fmt::blob::seal_chunk_v2(
                        &*upload.key()?,
                        &vault_id,
                        chunk_size,
                        &bytes,
                        compress,
                    )?;
                    drop(bytes);
                    let id = upload.put(sealed)?;
                    chunk_ids.extend_from_slice(&id);
                }
                offset += len as u64;
                progress.on_progress(offset, req.size);
                upload.check()?;
            }
        }
        // Delta slot zero is the old key, not the fresh chunk/preview key.
        let thumb = if let Some((jpeg, width, height)) = preview.filter(|_| delta.is_none()) {
            let sealed = fmt::seal_thumb(&*upload.key()?, &jpeg)?;
            Some(Thumb {
                blob_id: upload.put(sealed)?.to_vec(),
                width,
                height,
            })
        } else {
            None
        };
        if source.len()? != req.size {
            return Err(source_changed());
        }
        let mut info = FileInfo {
            format_version: if cdc_params.is_some() { 3 } else { 2 },
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size: req.size,
            content_hash: hash.finalize().as_bytes().to_vec(),
            file_key: Vec::new(),
            chunk_size,
            chunk_ids,
            thumb,
            media: Some(Media {
                mime: req.mime,
                width: req.width,
                height: req.height,
                duration_ms: req.duration_ms,
                taken_at_ms: req.taken_at_ms,
            }),
            chunk_lengths,
        };
        if base.as_ref().is_some_and(|b| info.content_hash != b.hash) {
            return Err(source_changed());
        }
        let (id, status) = self.mutation(
            request,
            || {
                upload.check()?;
                if let Some(base) = &base {
                    (base.validate)()?;
                }
                self.admit_transfer(request)
            },
            |p| {
                let mut dest = name.clone();
                let mut id = slot;
                let mut base_seq = 0;
                let mut status = UploadStatus::Uploaded;
                let existing = if base.is_some() {
                    p.unique_child(parent, &name)?
                } else {
                    p.child(parent, &name)?
                };
                if let Some(base) = &base {
                    let matches = match (&existing, base.node) {
                        (None, None) => !p.contains_node(slot)?,
                        (Some(node), Some((id, seq))) if browse::parse(&node.id)? == id => {
                            p.source(id)?.seq == seq
                        }
                        _ => false,
                    };
                    if !matches || !p.folder_path(base.scope.0, base.scope.1, parent, &name)? {
                        return Err(SsyncError::Conflict(
                            "folder sync upload base changed".into(),
                        ));
                    }
                }
                if let Some(existing) = existing {
                    if req.conflict_policy == ConflictPolicy::Skip {
                        return Ok((
                            vec![],
                            (browse::parse(&existing.id)?, UploadStatus::Skipped),
                        ));
                    }
                    if existing.kind != NodeKind::File {
                        return Err(SsyncError::Conflict(
                            "file and directory names collide".into(),
                        ));
                    }
                    match req.conflict_policy {
                        ConflictPolicy::Overwrite => {
                            id = browse::parse(&existing.id)?;
                            base_seq = p.source(id)?.seq;
                            status = UploadStatus::Overwritten;
                        }
                        ConflictPolicy::KeepBoth => {
                            for n in 2.. {
                                upload.check()?;
                                dest = available_name(&name, n);
                                if p.child(parent, &dest)?.is_none() {
                                    break;
                                }
                            }
                            status = UploadStatus::KeptBoth;
                        }
                        ConflictPolicy::Skip => unreachable!(),
                    }
                }
                let key = upload.key()?;
                let file = if let Some(plan) = &delta {
                    let original = p.source(id)?;
                    plan.build(&original, &info, &fingerprints, &key)?
                } else {
                    let mut file = info.clone();
                    file.file_key.extend_from_slice(key.as_bytes());
                    file
                };
                Ok((
                    vec![Op::put(PutNode {
                        id: id.to_vec(),
                        parent_id: parent.to_vec(),
                        name: dest,
                        kind: fmt::NodeKind::File as i32,
                        mtime_ms: req.mtime_ms,
                        base_seq,
                        file: Some(file),
                    })],
                    (id, status),
                ))
            },
        )?;
        if keep_fingerprints && status != UploadStatus::Skipped {
            // Publication is authoritative even if the local optimization cannot be saved.
            let _ = self.remember_upload(
                request,
                id,
                std::mem::take(&mut info.content_hash),
                std::mem::take(&mut info.chunk_ids),
                fingerprints,
            );
        }
        Ok(UploadResult {
            status,
            node: self.result_node(request, id)?,
        })
    }
}

#[cfg(test)]
mod cancel_token_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn backoff_sleep_wakes_on_cancel_and_stays_cancelled() {
        let token = Arc::new(CancelToken::new());
        assert_eq!(token.sleep(Duration::from_millis(1)), Ok(()));
        let (tx, rx) = std::sync::mpsc::channel();
        let sleeper = token.clone();
        let worker = std::thread::spawn(move || {
            tx.send(()).unwrap();
            sleeper.sleep(Duration::from_secs(600))
        });
        rx.recv().unwrap();
        let started = Instant::now();
        token.cancel();
        assert_eq!(worker.join().unwrap(), Err(SsyncError::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(token.sleep(Duration::ZERO), Err(SsyncError::Cancelled));
    }

    #[test]
    fn cancel_waits_for_a_fenced_write_and_refuses_later_ones() {
        let token = Arc::new(CancelToken::new());
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release_tx, release) = std::sync::mpsc::channel::<()>();
        let done = Arc::new(AtomicBool::new(false));
        let (writer_token, writer_done) = (token.clone(), done.clone());
        let writer = std::thread::spawn(move || {
            writer_token.fenced(|| {
                entered_tx.send(()).unwrap();
                release.recv().unwrap();
                writer_done.store(true, Ordering::SeqCst);
                Ok(())
            })
        });
        entered.recv().unwrap();
        let canceller_token = token.clone();
        let canceller = std::thread::spawn(move || canceller_token.cancel());
        release_tx.send(()).unwrap();
        canceller.join().unwrap();
        // `cancel` returned: the in-flight write had already finished.
        assert!(done.load(Ordering::SeqCst));
        assert_eq!(writer.join().unwrap(), Ok(()));
        let mut ran = false;
        assert_eq!(
            token.fenced(|| {
                ran = true;
                Ok(())
            }),
            Err(SsyncError::Cancelled)
        );
        assert!(!ran);
    }

    #[test]
    fn cancel_interrupts_registered_transport() {
        let token = CancelToken::new();
        let stop = Arc::new(ssync_net::TransportInterrupt::new());
        token.register(&stop).unwrap();
        assert!(!stop.is_interrupted());
        token.cancel();
        assert!(stop.is_interrupted());
        let late = Arc::new(ssync_net::TransportInterrupt::new());
        assert_eq!(token.register(&late), Err(SsyncError::Cancelled));
    }
}
