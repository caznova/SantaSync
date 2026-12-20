use super::*;
use ssync_core::{
    ByteSource, ConflictKind, ConflictPolicy, Node, NodeKind, ROOT_ID, SortKey, TransferProgress,
    UploadCandidate, UploadRequest, UploadStatus,
};
use ssync_writer::{ImportOptions, ImportSource, Progress};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Component, PathBuf},
};

#[derive(Clone, Default)]
pub(super) struct Jobs(Arc<Mutex<HashMap<String, Arc<CancelToken>>>>);

pub(crate) struct Job {
    pub id: String,
    pub cancel: Arc<CancelToken>,
    registry: Jobs,
}

impl Jobs {
    fn register(&self, p: &Value) -> Result<Job> {
        let id = optional(p, "job_id")?
            .filter(|id| !id.is_empty())
            .map_or_else(
                || ssync_format::random_id().map(hex::encode),
                |id| Ok(id.to_owned()),
            )?;
        let mut jobs = self.0.lock().unwrap();
        if jobs.contains_key(&id) {
            return Err(invalid());
        }
        let cancel = Arc::new(CancelToken::new());
        jobs.insert(id.clone(), cancel.clone());
        Ok(Job {
            id,
            cancel,
            registry: self.clone(),
        })
    }

    pub fn cancel(&self, id: Option<&str>) -> bool {
        let jobs = self.0.lock().unwrap();
        let mut found = false;
        for (key, cancel) in jobs.iter() {
            if id.is_none_or(|id| id == key) {
                cancel.cancel();
                found = true;
            }
        }
        found
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.registry.0.lock().unwrap().remove(&self.id);
    }
}

pub(super) fn local_path(s: &str) -> Result<PathBuf> {
    let path = Path::new(s);
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(invalid());
    }
    #[cfg(windows)]
    if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
    {
        return Err(invalid());
    }
    Ok(path.components().collect())
}

pub(super) fn checked_dir(path: &Path, private: &Path) -> Result<File> {
    let path = local_path(path.to_str().ok_or_else(invalid)?)?;
    let state = ssync_win32::stat(private)?;
    let mut base = PathBuf::new();
    let mut held = None;
    for part in path.components() {
        base.push(part);
        held = Some(match part {
            Component::Prefix(_) => continue,
            Component::RootDir => ssync_win32::open_dir_nofollow(&base)?,
            Component::Normal(name) => {
                #[cfg(windows)]
                {
                    let name = name.to_str().ok_or_else(invalid)?;
                    if crate::vfs::blocked(name) {
                        return Err(invalid());
                    }
                    ssync_win32::openat_dir_nofollow(held.as_ref().ok_or_else(invalid)?, name)?
                }
                #[cfg(unix)]
                {
                    let dir: &File = held.as_ref().ok_or_else(invalid)?;
                    File::from(
                        rustix::fs::openat(
                            dir,
                            name,
                            rustix::fs::OFlags::DIRECTORY
                                | rustix::fs::OFlags::NOFOLLOW
                                | rustix::fs::OFlags::CLOEXEC,
                            rustix::fs::Mode::empty(),
                        )
                        .map_err(std::io::Error::from)?,
                    )
                }
            }
            _ => return Err(invalid()),
        });
        let id = ssync_win32::file_info(held.as_ref().unwrap())?;
        if (id.dev, id.ino) == (state.dev, state.ino) {
            return Err(invalid());
        }
    }
    held.ok_or_else(invalid)
}

pub(super) fn open_source(path: &Path, private: &Path) -> Result<File> {
    let dir = checked_dir(path.parent().ok_or_else(invalid)?, private)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(invalid)?;
    ssync_win32::check_name(name)?;
    #[cfg(windows)]
    if crate::vfs::blocked(name) {
        return Err(invalid());
    }
    #[cfg(windows)]
    let file = ssync_win32::openat_file_nofollow_ro(&dir, name)?;
    #[cfg(unix)]
    let file = File::from(
        rustix::fs::openat(
            &dir,
            name,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::NONBLOCK
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .map_err(std::io::Error::from)?,
    );
    if !ssync_win32::file_info(&file)?.is_file {
        return Err(invalid());
    }
    Ok(file)
}

pub(super) fn mtime(id: ssync_win32::FileIdentity) -> i64 {
    if cfg!(windows) {
        id.mtime_100ns.saturating_sub(116_444_736_000_000_000) / 10_000
    } else {
        id.mtime_100ns / 10_000
    }
}

fn basename(path: &Path) -> Result<String> {
    Ok(ssync_format::normalize_name(
        path.file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(invalid)?,
    )?)
}

fn segments(path: &str) -> Result<Vec<String>> {
    path.split('/')
        .map(|s| ssync_format::normalize_name(s).map_err(Into::into))
        .collect()
}

fn upload_request(
    parent_id: String,
    name: String,
    id: ssync_win32::FileIdentity,
    conflict_policy: ConflictPolicy,
    thumb: Option<Vec<u8>>,
) -> UploadRequest {
    UploadRequest {
        parent_id,
        mime: mime_for_name(&name).into(),
        name,
        size: id.size,
        mtime_ms: mtime(id),
        taken_at_ms: 0,
        width: 0,
        height: 0,
        duration_ms: 0,
        thumb,
        conflict_policy,
    }
}

struct Source {
    file: Mutex<File>,
    id: ssync_win32::FileIdentity,
}

impl ByteSource for Source {
    fn len(&self) -> ssync_core::Result<u64> {
        if ssync_win32::file_info(&self.file.lock().unwrap())? != self.id {
            return Err(SsyncError::Cancelled);
        }
        Ok(self.id.size)
    }
    fn read(&self, offset: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
        self.len()?;
        let mut buf = Zeroizing::new(vec![0; len as usize]);
        {
            let mut f = self.file.lock().unwrap();
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(&mut buf)?;
        }
        self.len()?;
        Ok(std::mem::take(&mut *buf))
    }
}

struct Meter<'a> {
    event: &'static str,
    job: &'a Job,
    start: std::time::Instant,
    progress: Mutex<Progress>,
}
impl Meter<'_> {
    fn emit(&self, phase: &str) {
        let p = self.progress.lock().unwrap();
        event(
            self.event,
            json!({"job_id":self.job.id,"phase":phase,"files_done":p.files_done,
            "files_total":p.files_total,"bytes_done":p.bytes_done,"bytes_total":p.bytes_total,
            "bytes_per_second":p.bytes_per_second}),
        );
    }

    fn finish<T>(&self, result: &Result<T>) {
        self.emit(if result.is_ok() {
            "done"
        } else if self.job.cancel.is_cancelled() {
            "cancelled"
        } else {
            "failed"
        });
    }
}
impl TransferProgress for Meter<'_> {
    fn on_progress(&self, done: u64, total: u64) {
        let mut p = self.progress.lock().unwrap();
        p.bytes_total = total;
        p.bytes_done = done;
        p.bytes_per_second = done as f64 / self.start.elapsed().as_secs_f64().max(0.001);
        drop(p);
        self.emit(if self.event == "upload_progress" {
            "uploading"
        } else {
            "exporting"
        });
    }
}

const MAX_THUMBNAIL_SOURCE_BYTES: u64 = 32 << 20;

fn image_preview(mime: &str, file: &mut File) -> Option<Vec<u8>> {
    if !mime.starts_with("image/") {
        return None;
    }
    let info = ssync_win32::file_info(file).ok()?;
    if !info.is_file || info.size == 0 || info.size > MAX_THUMBNAIL_SOURCE_BYTES {
        return None;
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(info.size as usize));
    file.take(MAX_THUMBNAIL_SOURCE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let _ = file.seek(SeekFrom::Start(0));
    if bytes.is_empty() || bytes.len() as u64 > MAX_THUMBNAIL_SOURCE_BYTES {
        return None;
    }
    ssync_core::upload_thumbnail(&bytes).map(|(jpeg, _, _)| jpeg)
}

impl Daemon {
    pub(super) fn durable_preview<'a>(
        &self,
        mime: &'a str,
        name: &str,
        _: &Path,
        open: impl FnOnce() -> Option<File>,
        valid: impl FnOnce(&File) -> bool,
    ) -> (&'a str, u32, u32, u64, Option<Vec<u8>>) {
        let mime = if mime.is_empty() {
            mime_for_name(name)
        } else {
            mime
        };
        let thumb = if mime.starts_with("image/")
            && let Some(mut file) = open()
        {
            image_preview(mime, &mut file).filter(|_| valid(&file))
        } else {
            None
        };
        (mime, 0, 0, 0, thumb)
    }

    pub(crate) fn register_transfer(&self, method: &str, p: &Value) -> Result<Option<Job>> {
        Ok(match method {
            "upload_file" | "import_folder" => Some(self.uploads.register(p)?),
            "export_nodes" => Some(self.exports.register(p)?),
            _ => None,
        })
    }

    pub(crate) fn transfer(&self, method: &str, p: &Value, job: &Job) -> Result<Value> {
        check_cancel(&job.cancel)?;
        self.unlocked()?;
        let meter = Meter {
            event: if method == "export_nodes" {
                "export_progress"
            } else {
                "upload_progress"
            },
            job,
            start: std::time::Instant::now(),
            progress: Default::default(),
        };
        meter.emit("preparing");
        let result = match method {
            "upload_file" => self.upload_file(p, &meter),
            "import_folder" => self.import(p, &meter),
            "export_nodes" => self.export(p, &meter),
            _ => Err(invalid()),
        };
        if method != "export_nodes" {
            self.upload_cooldown.observe(&result);
        }
        meter.finish(&result);
        result
    }

    fn directory(&self, id: &str) -> Result<()> {
        if self.state.vault.get_node(id.into())?.kind != NodeKind::Dir {
            return Err(invalid());
        }
        Ok(())
    }

    fn upload_file(&self, p: &Value, meter: &Meter<'_>) -> Result<Value> {
        self.check_upload_admission()?;
        let path = local_path(required(p, "local_path")?)?;
        let mut parts = match optional(p, "relative_path")? {
            Some(path) => segments(path)?,
            None => vec![basename(&path)?],
        };
        let name = parts.pop().ok_or_else(invalid)?;
        let policy = durable::conflict_policy(p)?;
        let thumbnails = boolean(p, "thumbnails", true)?;
        let meta = ssync_win32::stat(&path)?;
        let source = if meta.is_dir && !meta.is_reparse {
            checked_dir(&path, &self.state.dir)?;
            None
        } else {
            let file = open_source(&path, &self.state.dir)?;
            Some(Source {
                id: ssync_win32::file_info(&file)?,
                file: Mutex::new(file),
            })
        };
        meter.progress.lock().unwrap().files_total = 1;
        let mut parent = if let Some(id) = optional(p, "parent_id")?.filter(|s| !s.is_empty()) {
            self.directory(id)?;
            id.to_owned()
        } else {
            let dir = optional(p, "remote_dir")?
                .filter(|s| !s.is_empty())
                .unwrap_or("/")
                .strip_prefix('/')
                .ok_or_else(invalid)?
                .trim_end_matches('/');
            if !dir.is_empty() {
                parts.splice(..0, segments(dir)?);
            }
            ROOT_ID.to_owned()
        };
        let v = &self.state.vault;
        for part in parts {
            check_cancel(&meter.job.cancel)?;
            let existing = v.lookup_exact_children(&parent, &part)?;
            parent = match existing.as_slice() {
                [n] if n.kind == NodeKind::Dir => n.id.clone(),
                [n] if policy == ConflictPolicy::Skip => {
                    return Ok(json!({"job_id":meter.job.id,
                    "status":"skipped","node":browse::node(n.clone()),"head_seq":self.state.head()?}));
                }
                [] => v.create_folder(parent, part)?.id,
                _ => {
                    return Err(SsyncError::Conflict(
                        "upload parent is ambiguous or not a directory".into(),
                    )
                    .into());
                }
            };
        }
        let Some(source) = source else {
            check_cancel(&meter.job.cancel)?;
            let mut name = name;
            let mut status = "uploaded";
            if let Some(n) = v.lookup_exact_children(&parent, &name)?.into_iter().next() {
                if policy == ConflictPolicy::Skip
                    || (policy == ConflictPolicy::Overwrite && n.kind == NodeKind::Dir)
                {
                    return Ok(
                        json!({"job_id":meter.job.id,"status":"skipped","node":browse::node(n),"head_seq":self.state.head()?}),
                    );
                }
                if policy == ConflictPolicy::Overwrite {
                    return Err(invalid());
                }
                let base = &name;
                let found = (2..=1000)
                    .map(|i| {
                        let suffix = format!(" ({i})");
                        let len = base
                            .floor_char_boundary(ssync_format::name::MAX_NAME_BYTES - suffix.len());
                        format!("{}{suffix}", &base[..len])
                    })
                    .find_map(
                        |candidate| match v.lookup_exact_children(&parent, &candidate) {
                            Ok(nodes) if nodes.is_empty() => Some(Ok(candidate)),
                            Ok(_) => None,
                            Err(e) => Some(Err(e)),
                        },
                    )
                    .transpose()?;
                name = found.ok_or_else(invalid)?;
                status = "kept_both";
            }
            let n = v.create_folder(parent, name)?;
            meter.progress.lock().unwrap().files_done = 1;
            return Ok(
                json!({"job_id":meter.job.id,"status":status,"node":browse::node(n),"head_seq":self.catalog_changed()?}),
            );
        };
        let thumb = if thumbnails {
            image_preview(mime_for_name(&name), &mut source.file.lock().unwrap())
        } else {
            Some(Vec::new())
        };
        let req = upload_request(parent, name, source.id, policy, thumb);
        let r = v.upload_stream(req, &source, meter, &meter.job.cancel)?;
        meter.progress.lock().unwrap().files_done = 1;
        let status = match r.status {
            UploadStatus::Uploaded => "uploaded",
            UploadStatus::Skipped => "skipped",
            UploadStatus::Overwritten => "overwritten",
            UploadStatus::KeptBoth => "kept_both",
        };
        Ok(
            json!({"job_id":meter.job.id,"status":status,"node":browse::node(r.node),"head_seq":self.catalog_changed()?}),
        )
    }

    fn import(&self, p: &Value, meter: &Meter<'_>) -> Result<Value> {
        self.check_upload_admission()?;
        let path = local_path(required(p, "local_path")?)?;
        let to = required(p, "remote_dir")?;
        let jobs = browse::number(p, "jobs", Some(16))?;
        if !(1..=256).contains(&jobs) {
            return Err(invalid());
        }
        let thumbnails = boolean(p, "thumbnails", true)?;
        let compression = boolean(p, "compression", ImportOptions::default().compression)?;
        let meta = ssync_win32::stat(&path)?;
        let r = if meta.is_file {
            let out = self.upload_file(
                &json!({"local_path":path,"remote_dir":to,"thumbnails":thumbnails,
                "conflict_policy":"overwrite"}),
                meter,
            )?;
            json!({"job_id":meter.job.id,"imported_files":u64::from(out["status"] != "skipped"),
                "unchanged_files":u64::from(out["status"] == "skipped"),"created_directories":0,"failed_count":0,"skipped_count":0})
        } else {
            checked_dir(&path, &self.state.dir)?;
            let source = ImportSource::open(&path)?;
            let c = self.state.credentials()?;
            let options = ImportOptions {
                to: to.into(),
                jobs: jobs as usize,
                thumbnails,
                compression,
                device_name: c.device,
                ..Default::default()
            };
            let stop = Arc::new(TransportInterrupt::new());
            meter.job.cancel.register(&stop)?;
            let remote = ImportRetries::new(c.remote.into_leaf().with_interrupt(stop.clone()))
                .with_interrupt(stop);
            let report = source.import_with_session(
                &remote,
                &c.master,
                c.id,
                &self.state.dir,
                &options,
                |p| {
                    meter.progress.lock().unwrap().clone_from(p);
                    meter.emit(if p.totals_known {
                        "uploading"
                    } else {
                        "preparing"
                    });
                },
            )?;
            json!({"job_id":meter.job.id,"imported_files":report.imported_files,"unchanged_files":report.unchanged_files,
                "created_directories":report.created_directories,"failed_count":report.failed.len(),"skipped_count":report.skipped.len()})
        };
        meter.emit("committing");
        self.sync()?;
        Ok(r)
    }
}

pub(super) fn mime_for_name(name: &str) -> &'static str {
    match Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "avif" => "image/avif",
        "dng" => "image/x-adobe-dng",
        "ico" => "image/x-icon",
        "tiff" | "tif" => "image/tiff",
        "bmp" => "image/bmp",
        "mov" => "video/quicktime",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "3gp" => "video/3gpp",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "ogg" | "oga" => "audio/ogg",
        "opus" => "audio/opus",
        "txt" | "md" => "text/plain",
        "csv" => "text/csv",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

const MAX_ENTRIES: usize = 50_000;
fn kind(k: NodeKind) -> &'static str {
    match k {
        NodeKind::Dir => "dir",
        NodeKind::File => "file",
    }
}

#[derive(Default)]
struct Selection {
    paths: Vec<PathBuf>,
    candidates: Vec<UploadCandidate>,
    entries: usize,
    bytes: u64,
}
impl Selection {
    fn add(&mut self, p: PathBuf, relative_path: String, meta: &fs::Metadata) -> Result<()> {
        let size = if meta.is_file() { meta.len() } else { 0 };
        self.bytes = self.bytes.checked_add(size).ok_or_else(invalid)?;
        let mtime_ms = mtime(ssync_win32::stat(&p)?);
        self.paths.push(p);
        self.candidates.push(UploadCandidate {
            relative_path,
            size,
            mtime_ms,
            kind: if meta.is_file() {
                NodeKind::File
            } else {
                NodeKind::Dir
            },
            content_hash: None,
        });
        Ok(())
    }
    fn expand(&mut self, root: PathBuf, private: &Path) -> Result<()> {
        self.entries += 1;
        if self.entries > MAX_ENTRIES {
            return Err(invalid());
        }
        let mut stack = vec![(root, String::new())];
        while let Some((path, prefix)) = stack.pop() {
            let meta = path.symlink_metadata()?;
            let info = ssync_win32::stat(&path)?;
            if info.is_reparse || (!meta.is_dir() && !meta.is_file()) {
                continue;
            }
            if path.canonicalize()?.starts_with(private) {
                return Err(invalid());
            }
            let name = basename(&path)?;
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if meta.is_file() {
                open_source(&path, private)?;
                self.add(path, relative, &meta)?;
                continue;
            }
            let _dir = checked_dir(&path, private)?;
            let mut children = Vec::new();
            for entry in path.read_dir()? {
                self.entries += 1;
                if self.entries > MAX_ENTRIES {
                    return Err(invalid());
                }
                children.push(entry?.path());
            }
            children.sort_unstable();
            if children.is_empty() {
                self.add(path, relative, &meta)?;
            } else {
                stack.extend(children.into_iter().rev().map(|p| (p, relative.clone())));
            }
        }
        Ok(())
    }
}
impl Daemon {
    pub(super) fn conflicts(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let paths = strings(p, "local_paths")?;
        if boolean(p, "sync", false)? {
            self.sync()?;
        }
        let v = &self.state.vault;
        let parent = if let Some(id) = optional(p, "parent_id")?.filter(|s| !s.is_empty()) {
            self.directory(id)?;
            Some(id.to_owned())
        } else {
            v.resolve_dir_path(
                optional(p, "remote_dir")?
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/"),
            )?
        };
        let mut selection = Selection::default();
        for s in paths {
            selection.expand(local_path(s)?, &self.state.dir)?;
        }
        let Selection {
            paths,
            candidates,
            bytes,
            ..
        } = selection;
        let mut conflicts = Vec::new();
        if let Some(parent) = &parent {
            for hit in v.check_upload_conflicts(parent, &candidates)? {
                let c = &candidates[hit.index];
                conflicts.push(json!({"local_path":paths[hit.index],"relative_path":hit.relative_path,
                    "local_size":c.size,"local_mtime_ms":c.mtime_ms,"local_kind":kind(c.kind),
                    "conflict_kind":match hit.conflict_kind { ConflictKind::SameName => "same_name", ConflictKind::KindMismatch => "kind_mismatch" },
                    "likely_identical":hit.likely_identical,"existing":browse::node(hit.existing_node)}));
            }
        }
        let items: Vec<_> = candidates
            .iter()
            .zip(paths)
            .map(|(c, p)| {
                json!({"local_path":p,"relative_path":c.relative_path,
            "size":c.size,"mtime_ms":c.mtime_ms,"kind":kind(c.kind)})
            })
            .collect();
        Ok(
            json!({"parent_id":parent,"total_files":items.len(),"total_bytes":bytes,"items":items,"conflicts":conflicts}),
        )
    }
}

impl Daemon {
    fn export(&self, p: &Value, meter: &Meter<'_>) -> Result<Value> {
        let dest = local_path(required(p, "dest_dir")?)?;
        checked_dir(&dest, &self.state.dir)?;
        let mut plan = Vec::new();
        let mut dirs = 0u64;
        let v = &self.state.vault;
        let mut stack = strings(p, "ids")?
            .into_iter()
            .rev()
            .map(|id| v.get_node(id.into()).map(|n| (n, 0)))
            .collect::<ssync_core::Result<Vec<_>>>()?;
        while let Some((n, depth)) = stack.pop() {
            check_cancel(&meter.job.cancel)?;
            if depth >= 128
                || crate::vfs::blocked(&n.name)
                || plan.len() + stack.len() >= MAX_ENTRIES
            {
                return Err(invalid());
            }
            if n.kind == NodeKind::Dir {
                dirs += 1;
                let mut children = Vec::new();
                loop {
                    let page = v.list_children(
                        n.id.clone(),
                        SortKey::Name,
                        false,
                        children.len() as u32,
                        200,
                    )?;
                    let done = page.len() < 200;
                    children.extend(page);
                    if plan.len() + stack.len() + children.len() >= MAX_ENTRIES {
                        return Err(invalid());
                    }
                    if done {
                        break;
                    }
                }
                stack.extend(children.into_iter().rev().map(|n| (n, depth + 1)));
            } else {
                let mut progress = meter.progress.lock().unwrap();
                progress.files_total += 1;
                progress.bytes_total = progress
                    .bytes_total
                    .checked_add(n.size)
                    .ok_or_else(invalid)?;
            }
            plan.push((n, depth));
        }
        let stop = Arc::new(TransportInterrupt::new());
        meter.job.cancel.register(&stop)?;
        let mut parents = vec![dest];
        let mut done = 0u64;
        let total = meter.progress.lock().unwrap().bytes_total;
        for (n, depth) in plan {
            check_cancel(&meter.job.cancel)?;
            parents.truncate(depth + 1);
            let parent = parents.last().ok_or_else(invalid)?;
            let dir = checked_dir(parent, &self.state.dir)?;
            if n.kind == NodeKind::Dir {
                let name = unique(parent, &n, |name| {
                    #[cfg(windows)]
                    ssync_win32::mkdirat_nofollow(&dir, name)?;
                    #[cfg(unix)]
                    rustix::fs::mkdirat(&dir, name, rustix::fs::Mode::RWXU)
                        .map_err(std::io::Error::from)?;
                    Ok(true)
                })?;
                parents.push(name);
            } else {
                let path = unique(parent, &n, |name| {
                    match parent.join(name).symlink_metadata() {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
                        Err(e) => Err(e),
                        Ok(_) => Ok(false),
                    }
                })?;
                v.export_file_interruptible(
                    n.id,
                    path.to_str().ok_or_else(invalid)?.to_owned(),
                    stop.clone(),
                )?;
                done += n.size;
                meter.progress.lock().unwrap().files_done += 1;
                meter.on_progress(done, total);
            }
        }
        Ok(
            json!({"job_id":meter.job.id,"exported_files":meter.progress.lock().unwrap().files_done,"created_dirs":dirs,"bytes_written":done}),
        )
    }
}

fn unique(
    parent: &Path,
    n: &Node,
    mut make: impl FnMut(&str) -> std::io::Result<bool>,
) -> Result<PathBuf> {
    let name = &n.name;
    let ext = (n.kind == NodeKind::File)
        .then(|| Path::new(name).extension().and_then(|s| s.to_str()))
        .flatten();
    let (stem, suffix) = ext.map_or((name.as_str(), ""), |ext| {
        name.split_at(name.len() - ext.len() - 1)
    });
    for i in 1..=1000 {
        let candidate = if i == 1 {
            name.clone()
        } else {
            let marker = format!(" ({i})");
            let len = crate::vfs::MAX_COMPONENT_LEN - marker.len();
            let truncate = |s: &str, units| {
                s.char_indices()
                    .scan(0, |sum, (i, c)| {
                        *sum += c.len_utf16();
                        Some((i, *sum))
                    })
                    .find(|(_, sum)| *sum > units)
                    .map_or(s.len(), |(i, _)| i)
            };
            let suffix = &suffix[..truncate(suffix, len)];
            let stem = &stem[..truncate(stem, len - suffix.encode_utf16().count())];
            format!("{stem}{marker}{suffix}")
        };
        match make(&candidate) {
            Ok(true) => return Ok(parent.join(candidate)),
            Ok(false) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
    }
    Err(SsyncError::Conflict("destination already exists".into()).into())
}
