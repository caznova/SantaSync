//! Three-way folder reconciliation (local <-> vault) with `.ssyncignore`.
//!
//! Portable across Unix and Windows: plain `std::fs`, no descriptor tricks.
//! Remote deletes are always soft (`/.ssync-trash`), never a permanent purge,
//! and divergent edits are preserved as conflict copies.
#![forbid(unsafe_code)]

use super::{Selection, ignore};
use crate::{
    CancelToken, ConflictPolicy, NodeKind, Request, Result, SsyncError, TransferProgress,
    UploadRequest, Vault, browse, upload::UploadBase,
};
use rusqlite::params;
use ssync_format::{Hash, Id};
use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderSyncMode {
    OneWay,
    TwoWay,
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct TwoWaySyncResult {
    pub uploaded_added: u64,
    pub uploaded_edited: u64,
    pub downloaded_added: u64,
    pub downloaded_edited: u64,
    pub local_deleted: u64,
    pub remote_trashed: u64,
    pub conflicts_preserved: u64,
    pub unchanged: u64,
}

const CACHE: &str = "CREATE TABLE IF NOT EXISTS folder_sync_files(
    scope BLOB NOT NULL, path TEXT NOT NULL, stamp BLOB NOT NULL, hash BLOB NOT NULL,
    node BLOB NOT NULL, seq INTEGER NOT NULL, scan BLOB NOT NULL,
    PRIMARY KEY(scope,path), UNIQUE(scope,node)) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS folder_sync_inode ON folder_sync_files(scope,substr(stamp,1,16));";

struct LocalEntry {
    stamp: Vec<u8>,
    hash: Hash,
}
struct RemoteEntry {
    id: Id,
    seq: u64,
    hash: Hash,
    mtime_ms: i64,
}
struct BaseEntry {
    hash: Hash,
    node: Id,
    seq: u64,
}

/// Portable stat stamp: size + mtime nanos (the hash is the change oracle).
fn stamp(m: &std::fs::Metadata) -> Vec<u8> {
    let modified = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    [m.len(), modified as u64]
        .into_iter()
        .flat_map(u64::to_be_bytes)
        .collect()
}

fn now_stamp() -> String {
    // ponytail: local time formatting; switch to a time-zone aware formatter
    // when devices in different zones must produce identical conflict names.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let (y, mo, d, h, mi, s) = civil_from_unix(secs);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// Days-since-epoch to civil date (Howard Hinnant's algorithm).
fn civil_from_unix(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (
        if m <= 2 { y + 1 } else { y },
        m,
        d,
        (tod / 3600) as u32,
        (tod % 3600 / 60) as u32,
        (tod % 60) as u32,
    )
}

struct Source(File);
impl TransferProgress for Source {
    fn on_progress(&self, _: u64, _: u64) {}
}
impl Source {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_at(&self.0, buf, offset)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::FileExt::seek_read(&self.0, buf, offset)
        }
    }
}
impl crate::upload::ByteSource for Source {
    fn len(&self) -> Result<u64> {
        Ok(self.0.metadata()?.len())
    }
    fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
        let mut out = vec![0; len as usize];
        let mut at = 0;
        while at < out.len() {
            match self.read_at(&mut out[at..], offset + at as u64)? {
                0 => break,
                n => at += n,
            }
        }
        out.truncate(at);
        Ok(out)
    }
}

struct Engine<'a> {
    vault: &'a Vault,
    request: Request,
    root: PathBuf,
    remote: Id,
    scope: Hash,
    selection: &'a Selection,
    ignore: ignore::IgnoreRules,
    device: String,
}

/// Reconcile `root` with the vault directory `remote_id` in both directions.
pub fn sync_two_way(
    vault: &Vault,
    root: &Path,
    remote_id: &str,
    selection: &Selection,
    cancel: &CancelToken,
) -> Result<TwoWaySyncResult> {
    vault.sync_now()?;
    cancel.check()?;
    let request = vault.unlocked()?.request()?;
    let remote = browse::parse(remote_id)?;
    let root = std::path::absolute(root)?;
    let root_meta = std::fs::symlink_metadata(&root)?;
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return Err(SsyncError::InvalidArgument(
            "folder sync root must be a real directory".into(),
        ));
    }
    // Scope tags the mode so OneWay and TwoWay baselines never mix (their
    // stamp formats differ).
    let mut hasher = blake3::Hasher::new();
    hasher.update(&remote);
    hasher.update(root.to_string_lossy().as_bytes());
    hasher.update(b"two-way");
    let scope = *hasher.finalize().as_bytes();
    let device: String = vault.with_db(|db| {
        db.query_row("SELECT device FROM config", [], |r| r.get(0))
            .map_err(Into::into)
    })?;
    Engine {
        vault,
        request,
        ignore: ignore::IgnoreRules::load(&root)?,
        root,
        remote,
        scope,
        selection,
        device,
    }
    .sync(cancel)
}

impl<'a> Engine<'a> {
    fn includes(&self, path: &str, is_dir: bool) -> bool {
        self.selection.includes(path)
            && !ignore::always_ignored(path)
            && !self.ignore.ignored(path, is_dir)
    }
    fn may_descend(&self, path: &str) -> bool {
        self.selection.may_descend(path)
            && !ignore::always_ignored(path)
            && !self.ignore.ignored(path, true)
    }

    fn db<T>(&self, use_db: impl FnOnce(&rusqlite::Connection) -> Result<T>) -> Result<T> {
        self.vault.with_db(use_db)
    }

    fn scan_local(
        &self,
        dir: &Path,
        prefix: &str,
        out: &mut HashMap<String, LocalEntry>,
    ) -> Result<()> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let meta = std::fs::symlink_metadata(entry.path())?;
            let is_dir = meta.is_dir();
            if meta.file_type().is_symlink() {
                continue; // Never follow or track symlinks.
            }
            if is_dir {
                if self.may_descend(&path) {
                    self.scan_local(&entry.path(), &path, out)?;
                }
                continue;
            }
            if !meta.is_file() || !self.includes(&path, false) {
                continue;
            }
            let mut hasher = blake3::Hasher::new();
            let mut file = File::open(entry.path())?;
            std::io::copy(&mut file, &mut hasher)?;
            let observed = stamp(&meta);
            if stamp(&std::fs::symlink_metadata(entry.path())?) != observed {
                return Err(SsyncError::Conflict(
                    "local file changed while hashing".into(),
                ));
            }
            out.insert(
                path,
                LocalEntry {
                    stamp: observed,
                    hash: *hasher.finalize().as_bytes(),
                },
            );
        }
        Ok(())
    }

    fn scan_remote(
        &self,
        parent: Id,
        prefix: &str,
        out: &mut HashMap<String, RemoteEntry>,
    ) -> Result<()> {
        let mut offset = 0u32;
        loop {
            let page = self.vault.list_children(
                hex::encode(parent),
                crate::SortKey::Name,
                false,
                offset,
                256,
            )?;
            let done = page.len() < 256;
            for node in page {
                if !ssync_format::is_valid_name(&node.name)
                    || matches!(node.name.as_str(), "" | "." | "..")
                    || node.name.contains(['/', '\\', '\0'])
                {
                    continue;
                }
                let path = if prefix.is_empty() {
                    node.name.clone()
                } else {
                    format!("{prefix}/{}", node.name)
                };
                if node.kind == NodeKind::Dir {
                    if self.may_descend(&path) {
                        self.scan_remote(browse::parse(&node.id)?, &path, out)?;
                    }
                    continue;
                }
                if !self.includes(&path, false) {
                    continue;
                }
                let src = self.vault.node_source(&node.id)?;
                let hash: Hash = src
                    .file
                    .as_ref()
                    .and_then(|f| f.content_hash.as_slice().try_into().ok())
                    .unwrap_or([0; 32]);
                out.insert(
                    path,
                    RemoteEntry {
                        id: src.id,
                        seq: src.seq,
                        hash,
                        mtime_ms: src.mtime_ms,
                    },
                );
            }
            if done {
                return Ok(());
            }
            offset += 256;
        }
    }

    fn load_base(&self) -> Result<HashMap<String, BaseEntry>> {
        self.db(|db| {
            db.execute_batch(CACHE)?;
            Ok(db
                .prepare_cached("SELECT path,hash,node,seq FROM folder_sync_files WHERE scope=?")?
                .query_map(params![self.scope], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        BaseEntry {
                            hash: r.get(1)?,
                            node: r.get(2)?,
                            seq: r.get(3)?,
                        },
                    ))
                })?
                .collect::<rusqlite::Result<HashMap<_, _>>>()?)
        })
    }

    fn save_base(&self, path: &str, stamp: &[u8], hash: &Hash, node: Id, seq: u64) -> Result<()> {
        let scan = ssync_format::random_id()?;
        self.db(|db| {
            // A remotely moved node may reappear under a new path.
            db.execute(
                "DELETE FROM folder_sync_files WHERE scope=? AND node=? AND path!=?",
                params![self.scope, node, path],
            )?;
            db.execute(
                "INSERT INTO folder_sync_files VALUES(?,?,?,?,?,?,?)
                 ON CONFLICT(scope,path) DO UPDATE SET stamp=excluded.stamp,hash=excluded.hash,
                 node=excluded.node,seq=excluded.seq,scan=excluded.scan",
                params![self.scope, path, stamp, hash, node, seq, scan],
            )?;
            Ok(())
        })
    }

    fn drop_base(&self, path: &str) -> Result<()> {
        self.db(|db| {
            db.execute(
                "DELETE FROM folder_sync_files WHERE scope=? AND path=?",
                params![self.scope, path],
            )?;
            Ok(())
        })
    }

    fn sync(&self, cancel: &CancelToken) -> Result<TwoWaySyncResult> {
        let mut local = HashMap::new();
        self.scan_local(&self.root, "", &mut local)?;
        cancel.check()?;
        let mut remote = HashMap::new();
        self.scan_remote(self.remote, "", &mut remote)?;
        cancel.check()?;
        let base = self.load_base()?;

        let mut result = TwoWaySyncResult::default();
        let mut paths: BTreeSet<&String> = BTreeSet::new();
        paths.extend(local.keys());
        paths.extend(remote.keys());
        paths.extend(base.keys());
        for path in paths {
            cancel.check()?;
            let l = local.get(path);
            let r = remote.get(path);
            let b = base.get(path);
            let local_changed = matches!((l, b), (Some(l), Some(b)) if l.hash != b.hash)
                || matches!((l, b), (Some(_), None));
            let remote_changed = matches!((r, b), (Some(r), Some(b)) if r.id != b.node || r.seq != b.seq)
                || matches!((r, b), (Some(_), None));
            match (l, r) {
                (Some(l), Some(r)) => {
                    if l.hash == r.hash {
                        self.save_base(path, &l.stamp, &l.hash, r.id, r.seq)?;
                        result.unchanged += 1;
                    } else if local_changed && remote_changed {
                        self.conflict(path, r, cancel, &mut result)?;
                    } else if local_changed {
                        self.upload(path, Some((r.id, r.seq)), &l.stamp, &l.hash, cancel)?;
                        result.uploaded_edited += 1;
                    } else if remote_changed {
                        self.download(path, r, &mut result)?;
                        result.downloaded_edited += 1;
                    } else {
                        self.save_base(path, &l.stamp, &l.hash, r.id, r.seq)?;
                        result.unchanged += 1;
                    }
                }
                (Some(l), None) => match b {
                    None => {
                        self.upload(path, None, &l.stamp, &l.hash, cancel)?;
                        result.uploaded_added += 1;
                    }
                    Some(_) if local_changed => {
                        // Remote was deleted but local edited: keep local and re-upload.
                        self.upload(path, None, &l.stamp, &l.hash, cancel)?;
                        result.uploaded_edited += 1;
                    }
                    Some(b) => {
                        self.remove_local(path, b)?;
                        result.local_deleted += 1;
                    }
                },
                (None, Some(r)) => {
                    if b.is_none() || remote_changed {
                        self.download(path, r, &mut result)?;
                        result.downloaded_added += 1;
                    } else {
                        self.trash_remote(path, r)?;
                        result.remote_trashed += 1;
                    }
                }
                (None, None) => {
                    if b.is_some() {
                        self.drop_base(path)?;
                    }
                }
            }
        }
        Ok(result)
    }

    fn local_path(&self, path: &str) -> PathBuf {
        self.root
            .join(path.replace('/', std::path::MAIN_SEPARATOR_STR))
    }

    /// Verify that no existing directory component under `self.root` along `path`
    /// is a symlink, creating missing parent directories only when `create_parents` is true.
    fn checked_local_target(&self, path: &str, create_parents: bool) -> Result<PathBuf> {
        let mut cur = self.root.clone();
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty()
            || parts
                .iter()
                .any(|p| matches!(*p, "." | "..") || p.contains(['\\', '\0']))
        {
            return Err(SsyncError::InvalidArgument(
                "unsafe folder sync path".into(),
            ));
        }
        for parent_part in &parts[..parts.len() - 1] {
            cur.push(parent_part);
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(SsyncError::Conflict(
                            "refusing to traverse a symlink or non-directory in folder sync".into(),
                        ));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && create_parents => {
                    std::fs::create_dir(&cur)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(cur.join(parts[parts.len() - 1]));
                }
                Err(e) => return Err(e.into()),
            }
        }
        cur.push(parts[parts.len() - 1]);
        Ok(cur)
    }

    fn remote_parent(&self, path: &str) -> Result<(Id, String)> {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        let mut at = self.remote;
        if !dir.is_empty() {
            for part in dir.split('/') {
                let found = self.vault.lookup_exact_children(&hex::encode(at), part)?;
                at = match found.as_slice() {
                    [node] if node.kind == NodeKind::Dir => browse::parse(&node.id)?,
                    [] => {
                        let node = self.vault.create_folder_at(
                            &self.request,
                            hex::encode(at),
                            part.to_string(),
                            None,
                            || Ok(()),
                        )?;
                        browse::parse(&node.id)?
                    }
                    _ => return Err(SsyncError::Conflict("remote file/folder collision".into())),
                };
            }
        }
        Ok((at, name.to_string()))
    }

    fn upload(
        &self,
        path: &str,
        base: Option<(Id, u64)>,
        stamp: &[u8],
        hash: &Hash,
        cancel: &CancelToken,
    ) -> Result<()> {
        let (parent, name) = self.remote_parent(path)?;
        let file = File::open(self.local_path(path))
            .map_err(|_| SsyncError::Conflict("local file vanished during folder sync".into()))?;
        let meta = file.metadata()?;
        let source = Source(file);
        let validate = || Ok(());
        let r = self.vault.upload_at(
            &self.request,
            UploadRequest {
                parent_id: hex::encode(parent),
                name,
                mime: "application/octet-stream".into(),
                size: meta.len(),
                mtime_ms: meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0),
                taken_at_ms: 0,
                width: 0,
                height: 0,
                duration_ms: 0,
                thumb: None,
                conflict_policy: ConflictPolicy::Overwrite,
            },
            &source,
            &source,
            cancel,
            Some(UploadBase {
                node: base,
                hash: *hash,
                new_id: base.is_none().then(ssync_format::random_id).transpose()?,
                scope: (self.remote, path),
                validate: &validate,
            }),
        )?;
        let published = self.vault.node_source(&r.node.id)?;
        if published
            .file
            .as_ref()
            .is_none_or(|f| f.content_hash.as_slice() != hash.as_slice())
        {
            return Err(SsyncError::Conflict(
                "remote file changed during folder sync".into(),
            ));
        }
        self.save_base(path, stamp, hash, published.id, published.seq)
    }

    /// Atomically materialize the remote head: temp sibling, fsync, rename.
    fn download(&self, path: &str, r: &RemoteEntry, _result: &mut TwoWaySyncResult) -> Result<()> {
        let dest = self.checked_local_target(path, true)?;
        if let Ok(meta) = std::fs::symlink_metadata(&dest)
            && (meta.file_type().is_symlink() || meta.is_dir())
        {
            return Err(SsyncError::Conflict(
                "refusing to overwrite a local symlink or directory".into(),
            ));
        }
        let tmp = dest.with_file_name(format!(
            ".ssync-stage-{}",
            hex::encode(ssync_format::random_id()?)
        ));
        self.vault
            .export_file(hex::encode(r.id), tmp.to_string_lossy().into_owned())?;
        {
            let f = File::open(&tmp)?;
            f.sync_all()?;
            drop(f);
        }
        std::fs::rename(&tmp, &dest)?;
        let set = |t: std::time::SystemTime| {
            let f = std::fs::OpenOptions::new().write(true).open(&dest)?;
            f.set_modified(t)
        };
        if r.mtime_ms > 0 {
            let _ =
                set(std::time::UNIX_EPOCH + std::time::Duration::from_millis(r.mtime_ms as u64));
        }
        let meta = std::fs::symlink_metadata(&dest)?;
        self.save_base(path, &stamp(&meta), &r.hash, r.id, r.seq)?;
        Ok(())
    }

    /// Delete a local file whose content still matches the tracked baseline.
    fn remove_local(&self, path: &str, b: &BaseEntry) -> Result<()> {
        let dest = self.checked_local_target(path, false)?;
        if let Ok(meta) = std::fs::symlink_metadata(&dest) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(SsyncError::Conflict(
                    "refusing to delete a local symlink or directory".into(),
                ));
            }
            let mut hasher = blake3::Hasher::new();
            let mut file = File::open(&dest)?;
            std::io::copy(&mut file, &mut hasher)?;
            if *hasher.finalize().as_bytes() != b.hash {
                return Err(SsyncError::Conflict(
                    "local file changed; refusing to delete".into(),
                ));
            }
            std::fs::remove_file(&dest)?;
        }
        self.drop_base(path)
    }

    /// Soft-delete into the shared Vault Trash; never a permanent purge.
    fn trash_remote(&self, path: &str, r: &RemoteEntry) -> Result<()> {
        self.vault.trash_nodes(vec![hex::encode(r.id)])?;
        self.drop_base(path)
    }

    /// Both sides changed: preserve zero bytes as a conflict copy.
    fn conflict(
        &self,
        path: &str,
        r: &RemoteEntry,
        cancel: &CancelToken,
        result: &mut TwoWaySyncResult,
    ) -> Result<()> {
        let dest = self.checked_local_target(path, false)?;
        let safe_device: String = self
            .device
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let safe_device = if safe_device.is_empty() {
            "device"
        } else {
            &safe_device
        };
        let name = path.rsplit_once('/').map_or(path, |(_, n)| n);
        let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
        let mut candidate = format!("{stem} (conflict {safe_device} {})", now_stamp());
        if !ext.is_empty() {
            candidate.push('.');
            candidate.push_str(ext);
        }
        let mut conflict_name = candidate.clone();
        let mut n = 1;
        while self
            .local_path(&conflict_path(path, &conflict_name))
            .exists()
        {
            conflict_name = format!("{candidate}.{n}");
            n += 1;
        }
        let conflict_rel = conflict_path(path, &conflict_name);
        std::fs::rename(&dest, self.local_path(&conflict_rel))?;
        let cmeta = std::fs::symlink_metadata(self.local_path(&conflict_rel))?;
        let chash = {
            let mut hasher = blake3::Hasher::new();
            let mut file = File::open(self.local_path(&conflict_rel))?;
            std::io::copy(&mut file, &mut hasher)?;
            *hasher.finalize().as_bytes()
        };
        self.upload(&conflict_rel, None, &stamp(&cmeta), &chash, cancel)?;
        self.download(path, r, &mut TwoWaySyncResult::default())?;
        result.conflicts_preserved += 1;
        Ok(())
    }
}

fn conflict_path(path: &str, name: &str) -> String {
    match path.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/{name}"),
        None => name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_names_split_stem_and_extension() {
        assert_eq!(
            conflict_path("docs/a.txt", "a (conflict x t).txt"),
            "docs/a (conflict x t).txt"
        );
        assert_eq!(conflict_path("a.txt", "b"), "b");
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_unix(0).0, 1970);
        let (y, mo, d, _, _, _) = civil_from_unix(1_700_000_000);
        assert_eq!((y, mo, d), (2023, 11, 14));
    }
}
