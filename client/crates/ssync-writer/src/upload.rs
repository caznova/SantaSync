use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::budget::Budget;
use crate::journal::{Decision, Journal, Skip};

use ssync_format::record::{FileInfo, Thumb};
use ssync_format::{FileKey, Hash, Id, blob_id, seal_chunk, seal_thumb};
use ssync_net::{
    MAX_BATCH_UPLOAD_BLOBS, MAX_MISSING_IDS, Remote, RemoteError, TransportInterrupt,
    UploadAdmission,
};

use crate::media;
use crate::progress::{FileProgress, Meter};
use crate::source::{Entry, Location, OpenFile, Source, timestamp};
use crate::state::{Stamp, State};
use crate::{Error, ImportOptions, Result};

/// Source failures are per-path; journal/remote failures must stop this run without making a
/// false receipt. Changed is separate so only that case is retried with a fresh key.
pub(crate) enum Problem {
    Changed,
    Source(String),
    Fatal(Error),
}
impl From<Error> for Problem {
    fn from(e: Error) -> Self {
        match e {
            Error::Format(ssync_format::Error::FileTooLarge) => Self::Source(e.to_string()),
            Error::Remote(
                ssync_net::RemoteError::HashMismatch | ssync_net::RemoteError::TooLarge,
            ) => Self::Source(e.to_string()),
            _ => Self::Fatal(e),
        }
    }
}
impl From<io::Error> for Problem {
    fn from(e: io::Error) -> Self {
        Self::Source(e.to_string())
    }
}
type FileResult<T> = std::result::Result<T, Problem>;

#[expect(
    clippy::large_enum_variant,
    reason = "FileInfo includes v2 slots; avoid boxing a transient upload result"
)]
pub(crate) enum Checked {
    Unchanged(Stamp, Skip),
    Upload(Stamp, Prepared),
}

pub(crate) struct Prepared {
    pub src: i64,
    pub info: FileInfo,
    pub thumb_failed: bool,
}

struct Part {
    index: i64,
    data: Vec<u8>,
    digest: Hash,
    cached: Option<Hash>,
}
struct Candidate {
    index: i64,
    data: Vec<u8>,
    digest: Hash,
    id: Hash,
    upload: bool,
}

/// `items` is at most one bounded window (`jobs`), never all chunks of a file. Don't pay for
/// a thread for the very common single-item window. scope joins all PUTs even on error.
fn parallel<T: Send, U: Send>(items: Vec<T>, f: impl Fn(T) -> Result<U> + Sync) -> Result<Vec<U>> {
    if items.len() <= 1 {
        return items.into_iter().map(f).collect();
    }
    std::thread::scope(|s| {
        let workers: Vec<_> = items.into_iter().map(|item| s.spawn(|| f(item))).collect();
        workers
            .into_iter()
            .map(|w| w.join().expect("blob worker panicked"))
            .collect()
    })
}

const BUSY_RETRIES: u32 = 2;
const MAX_BUSY_WAIT: Duration = Duration::from_secs(5);
const BUSY_BUDGET: Duration = Duration::from_secs(10);
const SLICE: Duration = Duration::from_millis(50);

/// How long one blob may wait out server refusals. Tests shorten these.
#[derive(Clone, Copy)]
struct Limits {
    max_wait: Duration,
    budget: Duration,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_wait: MAX_BUSY_WAIT,
            budget: BUSY_BUDGET,
        }
    }
}

#[derive(Default)]
struct Dispatch {
    active: usize,
    serial: bool,
    blocked: Option<RemoteError>,
}

/// FORMAT §1: only ciphertext below this size may share a batch request.
const SMALL_BLOB: usize = 64 * 1024;
/// Sealed bytes one file group may hold back for a batch. Beyond it, PUT now.
const MAX_DEFERRED_BYTES: usize = 4 << 20;

/// The sole chunk of single-chunk files, held until the group is acknowledged.
#[derive(Default)]
struct Deferred {
    blobs: Vec<(i64, Hash, Vec<u8>)>,
    bytes: usize,
}

pub(crate) struct Uploads<'a> {
    remote: &'a dyn Remote,
    stop: Option<&'a TransportInterrupt>,
    floor: Arc<UploadAdmission>,
    limits: Limits,
    dispatch: Mutex<Dispatch>,
    changed: Condvar,
    batching: std::sync::atomic::AtomicBool,
    deferred: Mutex<Deferred>,
}

impl<'a> Uploads<'a> {
    pub fn new(remote: &'a dyn Remote, stop: Option<&'a TransportInterrupt>) -> Self {
        Self {
            remote,
            stop,
            floor: remote.upload_admission().unwrap_or_default(),
            limits: Limits::default(),
            dispatch: Mutex::default(),
            changed: Condvar::new(),
            batching: false.into(),
            deferred: Mutex::default(),
        }
    }

    /// Opt-in: the caller has seen `batch_blobs` advertised.
    pub fn with_batching(self, enabled: bool) -> Self {
        self.batching
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
        self
    }

    fn batching(&self) -> bool {
        self.batching.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Hold back one small sole chunk; returns the bytes when they must be PUT now.
    fn defer(&self, src: i64, id: Hash, sealed: Vec<u8>) -> Option<Vec<u8>> {
        if !self.batching() || sealed.len() >= SMALL_BLOB {
            return Some(sealed);
        }
        let mut d = self.deferred.lock().unwrap();
        // A re-read file supersedes its earlier attempt: one blob per file per request.
        if let Some(i) = d.blobs.iter().position(|b| b.0 == src) {
            let (_, _, old) = d.blobs.swap_remove(i);
            d.bytes -= old.len();
        }
        if d.blobs.len() >= MAX_BATCH_UPLOAD_BLOBS
            || d.bytes.saturating_add(sealed.len()) > MAX_DEFERRED_BYTES
        {
            return Some(sealed);
        }
        d.bytes += sealed.len();
        d.blobs.push((src, id, sealed));
        None
    }

    /// Drop held blobs of a group that will not be published.
    pub fn discard_deferred(&self) {
        *self.deferred.lock().unwrap() = Deferred::default();
    }

    /// Make every held blob durable before the group's results are returned.
    /// The batch request is admitted, retried and refused exactly like one PUT:
    /// a rate refusal is the server's answer for this endpoint and credential and
    /// ends the run with its own code and delay, never masked by PUTs. Any other
    /// failure, including a lost reply, disables batching for the run and the same
    /// content-addressed blobs go through the individual PUT path, whose per-file
    /// outcome is exactly the unbatched one. Nothing is appended before this returns.
    pub fn flush_deferred(&self, results: &mut [FileResult<Checked>]) -> Result<()> {
        let Deferred { mut blobs, .. } = std::mem::take(&mut *self.deferred.lock().unwrap());
        if blobs.is_empty() {
            return Ok(());
        }
        let key = blake3::hash(&ssync_format::random_id()?);
        blobs.sort_by_cached_key(|(_, id, _)| *blake3::keyed_hash(key.as_bytes(), id).as_bytes());
        if self.batching() {
            let frames: Vec<(Hash, &[u8])> =
                blobs.iter().map(|(_, id, b)| (*id, b.as_slice())).collect();
            match self.admitted(|| self.remote.put_blobs_batch(&frames)) {
                Ok(r) if r.created.checked_add(r.existing) == Some(frames.len() as u32) => {
                    return Ok(());
                }
                Err(e @ Error::Remote(RemoteError::RateLimited { .. })) => return Err(e),
                // Already blocked by a peer's exhausted refusal: report that, as a PUT would.
                Err(e) if self.dispatch.lock().unwrap().blocked.is_some() => return Err(e),
                Err(Error::Remote(RemoteError::BadRequest(m))) if m == "import interrupted" => {
                    return Err(RemoteError::BadRequest(m).into());
                }
                Ok(_) | Err(_) => {}
            }
            self.batching
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        for (src, id, bytes) in blobs {
            if let Err(e) = self.put(&id, &bytes) {
                match Problem::from(e) {
                    Problem::Fatal(e) => return Err(e),
                    Problem::Changed => unreachable!("a PUT cannot observe a source change"),
                    Problem::Source(msg) => {
                        for r in results.iter_mut() {
                            if matches!(r, Ok(Checked::Upload(_, p))
                                if p.src == src && p.info.chunk_ids == id)
                            {
                                *r = Err(Problem::Source(msg.clone()));
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Two different waits end here. A live server floor is a retry wait: it is charged to
    /// this blob's `waited` and is bounded. Waiting for the serial slot behind an upload that
    /// is in flight is not a refusal of anything; it lasts as long as that upload's own
    /// transport bounds allow and is never charged. Both stay interruptible.
    fn permit(
        &self,
        waited: &mut Duration,
        refusal: Option<&RemoteError>,
    ) -> Result<Permit<'_, 'a>> {
        let mut state = self.dispatch.lock().unwrap();
        loop {
            crate::check_interrupt(self.stop)?;
            if let Some(e) = &state.blocked {
                return Err(e.clone().into());
            }
            // Read the governing refusal before the delay so a floor that expires in
            // between yields no wait instead of a refusal without one.
            let source = self.floor.refusal();
            let wait = self.floor.remaining();
            if wait.is_zero() {
                if !state.serial || state.active == 0 {
                    state.active += 1;
                    return Ok(Permit(self));
                }
                state = self.changed.wait_timeout(state, SLICE).unwrap().0;
                continue;
            }
            if wait > self.limits.max_wait
                || waited
                    .checked_add(wait)
                    .is_none_or(|all| all > self.limits.budget)
            {
                // The floor may have been set by a peer or extended since this blob's own
                // reply: report what actually governs it. Never invent a zero delay.
                return Err(source
                    .or_else(|| refusal.cloned())
                    .unwrap_or_else(|| RemoteError::RateLimited {
                        code: "rate_limited".into(),
                        retry_after: Some(wait),
                    })
                    .into());
            }
            let began = Instant::now();
            state = self.changed.wait_timeout(state, wait.min(SLICE)).unwrap().0;
            *waited += began.elapsed().min(wait);
        }
    }

    fn put(&self, id: &Hash, sealed: &[u8]) -> Result<()> {
        self.admitted(|| self.remote.put_blob(id, sealed))
            .map(|_| ())
    }

    /// One upload request under the shared floor: a short `upload_busy` is waited out and
    /// the identical request resent (at most `BUSY_RETRIES` times, one budget for all waits);
    /// anything else, `rate_limited` included, is returned as the server sent it.
    fn admitted<T>(&self, mut send: impl FnMut() -> ssync_net::RemoteResult<T>) -> Result<T> {
        let mut refusal = None;
        let mut waited = Duration::ZERO;
        let mut retries = BUSY_RETRIES;
        loop {
            let permit = self.permit(&mut waited, refusal.as_ref())?;
            let result = send();
            let delay = match &result {
                Err(RemoteError::RateLimited {
                    code,
                    retry_after: Some(delay),
                }) if code == "upload_busy" => *delay,
                _ => return result.map_err(Error::from),
            };
            let Err(error) = result else {
                unreachable!("matched a refusal")
            };
            {
                let mut state = self.dispatch.lock().unwrap();
                state.serial = true;
                if delay <= self.limits.max_wait {
                    self.floor.record_refusal("upload_busy", delay);
                }
                if retries == 0 || delay > self.limits.max_wait {
                    state.blocked.get_or_insert_with(|| error.clone());
                }
            }
            drop(permit);
            if retries == 0 || delay > self.limits.max_wait {
                return Err(error.into());
            }
            retries -= 1;
            refusal = Some(error);
        }
    }
}

struct Permit<'a, 'r>(&'a Uploads<'r>);
impl Drop for Permit<'_, '_> {
    fn drop(&mut self) {
        self.0.dispatch.lock().unwrap().active -= 1;
        self.0.changed.notify_all();
    }
}

pub(crate) fn probe_resume(
    remote: &dyn Remote,
    stop: Option<&TransportInterrupt>,
    mut ids: Vec<Hash>,
) -> Result<HashMap<Hash, bool>> {
    if ids.len() <= 64 {
        return Ok(HashMap::new());
    }
    let mut seen = HashSet::new();
    ids.retain(|id| seen.insert(*id));
    if ids.len() <= 64 {
        return Ok(HashMap::new());
    }
    drop(seen);
    let shuffle_key = blake3::hash(&ssync_format::random_id()?);
    let original_first = ids[0];
    ids.sort_by_cached_key(|id| *blake3::keyed_hash(shuffle_key.as_bytes(), id).as_bytes());
    if ids[0] == original_first {
        ids.rotate_left(1);
    }
    const MAX_BATCH: usize = {
        const BODY_LIMIT: usize = 1024 * 1024;
        const JSON_OVERHEAD: usize = 10;
        const HEX_ID_WITH_DELIMITERS: usize = 67;
        let by_body = (BODY_LIMIT - JSON_OVERHEAD) / HEX_ID_WITH_DELIMITERS;
        if by_body < MAX_MISSING_IDS {
            by_body
        } else {
            MAX_MISSING_IDS
        }
    };
    let mut present = HashMap::new();
    for batch in ids.chunks(MAX_BATCH) {
        crate::check_interrupt(stop)?;
        let missing = match remote.missing_blobs(batch) {
            Ok(ids) => ids,
            Err(RemoteError::NotFound) => break,
            Err(e) => return Err(e.into()),
        };
        let mut absent = missing.into_iter().peekable();
        for &id in batch {
            present.insert(id, absent.next_if_eq(&id).is_none());
        }
        if absent.peek().is_some() {
            return Err(RemoteError::Protocol("invalid missing subset".into()).into());
        }
    }
    Ok(present)
}

struct Upload<'a> {
    remote: &'a dyn Remote,
    resume: &'a HashMap<Hash, bool>,
    state: &'a Journal,
    resumed: bool,
    src: i64,
    size: u64,
    vault: Id,
    version: u32,
    chunk_size: u32,
    compress: bool,
    key: FileKey,
    attempted_read: bool,
}
impl Upload<'_> {
    fn part(&self, index: i64, data: Vec<u8>, loc: &Location) -> FileResult<Part> {
        let digest = *blake3::hash(&data).as_bytes();
        let previous = if self.resumed {
            self.state.chunk(self.src, index)?
        } else {
            None
        };
        let cached = match previous {
            Some((hash, id)) if digest == hash => Some(id),
            // A same-size, same-mtime edit since a previous attempt was noticed while rehashing.
            Some(_) if index >= 0 => {
                self.state.record_change(loc.leaf())?;
                return Err(Problem::Changed);
            }
            _ => None,
        };
        Ok(Part {
            index,
            data,
            digest,
            cached,
        })
    }

    fn window(&mut self, parts: Vec<Part>, uploads: &Uploads<'_>, sole: bool) -> Result<Vec<Hash>> {
        let seal = |i: i64, data: &[u8]| {
            if i < 0 {
                seal_thumb(&self.key, data)
            } else if matches!(self.version, 2 | 3) {
                ssync_format::blob::seal_chunk_v2(
                    &self.key,
                    &self.vault,
                    self.chunk_size,
                    data,
                    self.compress && ssync_format::blob::is_likely_compressible(None, None, data),
                )
            } else {
                seal_chunk(&self.key, i as u64, self.size, self.chunk_size, data)
            }
        };
        let candidates = parallel(parts, |p| {
            let present = match p.cached {
                Some(id) => match self.resume.get(&id) {
                    Some(&present) => present,
                    None => self.remote.has_blob(&id)?,
                },
                None => false,
            };
            let (data, id, upload) = match p.cached {
                Some(id) if present => (Vec::new(), id, false),
                _ => {
                    let bytes = seal(p.index, &p.data)?;
                    let id = blob_id(&bytes);
                    (bytes, id, true)
                }
            };
            Ok(Candidate {
                index: p.index,
                digest: p.digest,
                data,
                id,
                upload,
            })
        })?;
        let mut journal = Vec::new();
        let mut ids = Vec::new();
        let mut puts = Vec::new();
        for c in candidates {
            ids.push(c.id);
            if c.upload {
                journal.push((c.index, c.digest, c.id));
                puts.push((c.id, c.data));
            }
        }
        if !journal.is_empty() {
            self.state.remember(self.src, journal)?;
        }
        if sole && let [(id, _)] = puts.as_slice() {
            let id = *id;
            let (_, bytes) = puts.pop().unwrap();
            match uploads.defer(self.src, id, bytes) {
                Some(bytes) => puts.push((id, bytes)),
                None => return Ok(ids),
            }
        }
        parallel(puts, |(id, bytes)| uploads.put(&id, &bytes))?;
        Ok(ids)
    }

    fn stream(
        &mut self,
        file: &mut OpenFile<'_>,
        rel: &Path,
        files: &Files<'_>,
        jobs: usize,
        tracking: &mut FileProgress,
    ) -> FileResult<(FileInfo, bool)> {
        let count = if matches!(self.version, 2 | 3) {
            ssync_format::blob::writer_chunk_count_v2(self.size, self.chunk_size, files.framed)
        } else {
            ssync_format::blob::writer_chunk_count(self.size, self.chunk_size)
        }
        .map_err(Error::from)?;
        let jobs = jobs.min((16 << 20) / self.chunk_size as usize).max(1);
        let mut hasher = blake3::Hasher::new();
        let mut chunk_ids = Vec::with_capacity(count as usize * 32);
        let mut chunk_lengths = Vec::new();
        let mut read = 0;
        if self.version == 3 && self.size > 0 {
            let cdc = ssync_format::cdc::CdcParams::for_max_chunk(
                self.size,
                self.chunk_size,
                files.framed,
            )
            .map_err(Error::from)?;
            let mut buf = zeroize::Zeroizing::new(Vec::with_capacity(cdc.max_size as usize));
            let mut idx = 0i64;
            while read < self.size || !buf.is_empty() {
                let budget_bytes = (self.size - read + buf.len() as u64)
                    .min(jobs as u64 * u64::from(self.chunk_size))
                    .max(1);
                let _window = files
                    .buffers
                    .take(budget_bytes)
                    .ok_or_else(|| Error::State("chunk window exceeds memory budget".into()))?;
                let mut parts = Vec::new();
                while parts.len() < jobs && (read < self.size || !buf.is_empty()) {
                    let want = (cdc.max_size as usize)
                        .saturating_sub(buf.len())
                        .min((self.size - read) as usize);
                    if want > 0 {
                        if !self.attempted_read {
                            if let Err(change) = file.still_named() {
                                self.state.record_change(change)?;
                                return Err(Problem::Changed);
                            }
                            self.attempted_read = true;
                        }
                        let prev = buf.len();
                        buf.resize(prev + want, 0);
                        file.fd.read_exact(&mut buf[prev..])?;
                        read += want as u64;
                    }
                    let cut = cdc.cut_chunk(&buf, read == self.size);
                    let data = buf[..cut].to_vec();
                    buf.drain(..cut);
                    hasher.update(&data);
                    chunk_lengths.push(cut as u32);
                    let done = self.size - ((self.size - read) + buf.len() as u64);
                    tracking.read(cut as u64, done);
                    parts.push(self.part(idx, data, file.location)?);
                    idx += 1;
                }
                for id in self.window(parts, &files.uploads, false)? {
                    chunk_ids.extend_from_slice(&id);
                }
            }
        } else {
            for start in (0..count).step_by(jobs) {
                let bytes = (self.size - read).min(jobs as u64 * u64::from(self.chunk_size));
                let _window = files
                    .buffers
                    .take(bytes)
                    .ok_or_else(|| Error::State("chunk window exceeds memory budget".into()))?;
                let mut parts = Vec::new();
                for i in start..count.min(start + jobs as u64) {
                    let len = ssync_format::blob::chunk_len_for_version(
                        self.size,
                        self.chunk_size,
                        i,
                        self.version,
                    )
                    .map_err(Error::from)?;
                    let mut data = vec![0; len];
                    if !self.attempted_read {
                        // Both the stage lookup and the first buffer permit can wait.
                        // An observable replacement before this point isn't an unstable read.
                        if let Err(change) = file.still_named() {
                            self.state.record_change(change)?;
                            return Err(Problem::Changed);
                        }
                        self.attempted_read = true;
                    }
                    file.fd.read_exact(&mut data)?;
                    hasher.update(&data);
                    read += len as u64;
                    tracking.read(len as u64, read);
                    parts.push(self.part(i as i64, data, file.location)?);
                }
                for id in self.window(parts, &files.uploads, count == 1)? {
                    chunk_ids.extend_from_slice(&id);
                }
            }
        }
        let hash = *hasher.finalize().as_bytes();
        let input = media::identify(rel, &file.fd);
        let attempt = files.opts.thumbnails && !matches!(input, media::Input::Other);
        let (required, staged) = if files.check_thumbnail_journal {
            self.state.thumbnail(self.src, hash, attempt)?
        } else {
            (false, None)
        };
        let mut thumb = match staged {
            Some(t)
                if self
                    .remote
                    .has_blob(
                        t.blob_id
                            .as_slice()
                            .try_into()
                            .map_err(|_| Error::Corrupt)?,
                    )
                    .map_err(Error::from)? =>
            {
                Some(t)
            }
            _ => None,
        };
        let details = input.inspect(
            &file.fd,
            self.size,
            thumb.is_none() && (required || files.opts.thumbnails),
            &files.decoders,
        );
        if let Some(preview) = details.preview {
            let sealed = seal_thumb(&self.key, &preview.jpeg).map_err(Error::from)?;
            let id = blob_id(&sealed);
            self.state.remember_thumbnail(
                self.src,
                hash,
                *blake3::hash(&preview.jpeg).as_bytes(),
                id,
                preview.width,
                preview.height,
            )?;
            files.uploads.put(&id, &sealed)?;
            thumb = Some(Thumb {
                blob_id: id.to_vec(),
                width: preview.width,
                height: preview.height,
            });
        } else if required && thumb.is_none() {
            return Err(Problem::Source(
                "previously generated thumbnail is missing and could not be made again".into(),
            ));
        }
        if attempt && !required && thumb.is_none() {
            // Known ordinary failure. Only disarm this source's attempt, not
            // an obligation or another worker's attempt for identical bytes.
            self.state.no_preview(self.src)?;
        }
        let thumb_failed = details.expected && thumb.is_none();
        Ok((
            FileInfo {
                format_version: self.version,
                key_slots: Vec::new(),
                chunk_key_slots: Vec::new(),
                size: self.size,
                content_hash: hash.to_vec(),
                file_key: self.key.as_bytes().to_vec(),
                chunk_size: self.chunk_size,
                chunk_ids,
                thumb,
                media: details.media,
                chunk_lengths,
            },
            thumb_failed,
        ))
    }
}

pub(crate) struct Files<'a> {
    pub vault: Id,
    pub framed: bool,
    pub source: &'a Source,
    pub remote: &'a dyn Remote,
    pub resume: HashMap<Hash, bool>,
    pub uploads: Uploads<'a>,
    pub check_thumbnail_journal: bool,
    pub opts: &'a ImportOptions,
    pub meter: &'a Meter<'a>,
    pub pool: rayon::ThreadPool,
    pub buffers: Budget,
    pub decoders: media::DecodeBudget,
}

pub(crate) struct Work<'a> {
    pub index: usize,
    pub file: &'a Entry,
    pub loc: Location,
    pub parent: crate::state::Destination,
}

impl Files<'_> {
    /// Return in scan order even if preparation finishes out of order. Only this small block's
    /// results can queue behind a slow file; blob buffers never leave the worker that sent them.
    pub fn group(
        &self,
        state: &mut State,
        entries: &[Work<'_>],
    ) -> Result<Vec<FileResult<Checked>>> {
        let workers = self.opts.jobs.min(32).min(entries.len());
        // A lone large file still gets chunk parallelism; many files share one 16 MiB budget.
        let chunks = (self.opts.jobs.min(4) / workers).max(1);
        let mut stages: Vec<_> = state
            .stages(
                entries
                    .iter()
                    .map(|w| (w.parent, self.source.root.join(&w.loc.rel), w.file.stamp)),
                self.framed,
            )?
            .into_iter()
            .map(Some)
            .collect();
        let all_unchanged = stages
            .iter()
            .all(|s| matches!(s, Some(Decision::Unchanged(_))));
        if all_unchanged {
            // Don't short-circuit: each checked open is an independent source witness.
            let mut prefix_failed = false;
            for (w, plan) in entries.iter().zip(&mut stages) {
                let check = match w.loc.file() {
                    Ok(f) if f.stamp == w.file.stamp && f.stamp.change_ns != 0 => Ok(()),
                    Ok(_) => Err(w.loc.leaf()),
                    Err(e) => Err(e.change),
                };
                if let Err(change) = check {
                    prefix_failed |= matches!(change, crate::source::Change::Tree(_));
                    state.record_change(change)?;
                    *plan = None;
                }
            }
            if prefix_failed {
                stages.fill_with(|| None);
            }
        }
        if all_unchanged && stages.iter().all(Option::is_some) {
            // No bytes, keys or SQL worker needed. The coordinator still checks
            // the full witness after callbacks before it accepts each skip.
            return Ok(entries
                .iter()
                .zip(stages)
                .map(|(w, decision)| {
                    let Some(Decision::Unchanged(skip)) = decision else {
                        unreachable!("checked cohort")
                    };
                    FileProgress::new(self.meter, &w.loc.rel, w.file.stamp.size).finish();
                    Ok(Checked::Unchanged(w.file.stamp, skip))
                })
                .collect());
        }
        self.uploads.discard_deferred();
        let results = state.with_journal(workers, |db| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.pool.install(|| {
                    entries
                        .par_iter()
                        .zip(stages)
                        .map(|(w, stage)| {
                            let mut tracking =
                                FileProgress::new(self.meter, &w.loc.rel, w.file.stamp.size);
                            let result = self.prepare(db, w, stage, chunks, &mut tracking);
                            if !matches!(result, Err(Problem::Fatal(_))) {
                                tracking.finish();
                            }
                            result
                        })
                        .collect::<Vec<_>>()
                })
            }))
            .map_err(|_| Error::State("file worker panicked".into()))
        })?;
        let mut results = match results {
            Ok(results) => results,
            Err(e) => {
                self.uploads.discard_deferred();
                return Err(e);
            }
        };
        self.uploads.flush_deferred(&mut results)?;
        Ok(results)
    }

    fn prepare(
        &self,
        state: &Journal,
        w: &Work<'_>,
        mut planned: Option<Decision>,
        chunks: usize,
        tracking: &mut FileProgress,
    ) -> FileResult<Checked> {
        let mut observed = w.file.stamp;
        let rel = &w.loc.rel;
        let mut retried_read = false;
        let mut retried_skip = false;
        loop {
            let invalidate = || state.record_change(w.loc.leaf());
            let mut file = match w.loc.file() {
                Ok(file) => file,
                Err(e) => {
                    state.record_change(e.change)?;
                    return Err(e.error.into());
                }
            };
            let stamp = file.stamp;
            if stamp.change_ns == 0 {
                invalidate()?;
                return Err(Problem::Source("source has no usable change time".into()));
            }
            // One worker can disprove the shared parent of another cached plan.
            // Re-query rather than invalidating a sibling whose own receipt is current.
            if stamp != observed {
                invalidate()?;
                planned = None;
                observed = stamp;
            }
            let stage = match planned.take() {
                Some(stage) if !state.prefix_failed() => stage,
                _ => state.begin(w.parent, self.source.root.join(rel), stamp, self.framed)?,
            };
            let stage = match stage {
                Decision::Unchanged(skip) => match w.loc.matches(stamp) {
                    Ok(()) => {
                        return Ok(Checked::Unchanged(stamp, skip));
                    }
                    Err(change) => {
                        state.record_change(change)?;
                        if retried_skip {
                            return Err(Problem::Source(
                                "source changed before unchanged decision".into(),
                            ));
                        }
                        retried_skip = true;
                        continue;
                    }
                },
                Decision::Unreadable(seq) => {
                    return Err(Problem::Source(format!(
                        "seq {seq}: imported record unavailable or unauthenticated (use --repair)"
                    )));
                }
                Decision::TooLarge => {
                    return Err(Error::from(ssync_format::Error::FileTooLarge).into());
                }
                Decision::Upload(stage) => stage,
            };
            let src = stage.src;
            self.meter.update(|p| {
                p.current_file = Some(rel.to_owned());
                p.current_bytes = 0;
            });
            let mut upload = Upload {
                vault: self.vault,
                version: stage.version,
                chunk_size: stage.chunk_size,
                compress: self.opts.compression
                    && ssync_format::blob::is_likely_compressible(rel.to_str(), None, &[]),
                remote: self.remote,
                resume: &self.resume,
                state,
                src,
                key: stage.key,
                resumed: stage.resumed,
                size: stamp.size,
                attempted_read: false,
            };
            let result = upload.stream(&mut file, rel, self, chunks, tracking);
            if let Err(Problem::Fatal(e)) = result {
                return Err(Problem::Fatal(e));
            }
            let check = w.loc.matches(stamp).and_then(|()| {
                if crate::sys::fstat(&file.fd).is_ok_and(|s| timestamp(&s) == stamp) {
                    Ok(())
                } else {
                    Err(w.loc.leaf())
                }
            });
            if let Err(change) = check {
                state.record_change(change)?;
            } else if !matches!(result, Err(Problem::Changed)) {
                let (info, thumb_failed) = result?;
                return Ok(Checked::Upload(
                    stamp,
                    Prepared {
                        src,
                        info,
                        thumb_failed,
                    },
                ));
            }
            if !upload.attempted_read {
                if retried_skip {
                    return Err(Problem::Source(
                        "source repeatedly changed before reading".into(),
                    ));
                }
                retried_skip = true;
                continue;
            }
            if retried_read {
                return Err(Problem::Changed);
            }
            retried_read = true;
        }
    }
}

#[cfg(test)]
mod dispatch_test;
