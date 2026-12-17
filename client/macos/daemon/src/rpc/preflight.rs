use super::{
    Daemon, boolean, browse,
    explorer::{nonempty, normalize, strings},
};
use crate::error::invalid;
use anyhow::Result;
use serde_json::{Value, json};
use ssync_core::{ConflictKind, NodeKind, UploadCandidate};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const MAX_ENTRIES: usize = 50_000;
pub(super) fn mtime(meta: &fs::Metadata) -> i64 {
    meta.mtime()
        .saturating_mul(1000)
        .saturating_add(meta.mtime_nsec() / 1_000_000)
}
pub(super) fn basename(path: &Path) -> Result<String> {
    normalize(
        path.file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?,
    )
}
pub(super) fn local_path(s: &str) -> Result<PathBuf> {
    let p = Path::new(s);
    if p.components().any(|c| c == std::path::Component::ParentDir) {
        return Err(invalid());
    }
    // Strip trailing slashes so symlink_metadata and O_NOFOLLOW see the leaf itself.
    Ok(p.components().collect())
}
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
        self.paths.push(p);
        self.candidates.push(UploadCandidate {
            relative_path,
            size,
            mtime_ms: mtime(meta),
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
        let before = self.paths.len();
        let mut empty = None;
        let mut stack = vec![(root, String::new())];
        while let Some((path, prefix)) = stack.pop() {
            let meta = path.symlink_metadata()?;
            if !meta.is_dir() && !meta.is_file() {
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
                self.add(path, relative, &meta)?;
                continue;
            }
            let mut children = Vec::new();
            for entry in path.read_dir()? {
                self.entries += 1;
                if self.entries > MAX_ENTRIES {
                    return Err(invalid());
                }
                children.push(entry?.path());
            }
            children.sort_unstable();
            stack.extend(children.into_iter().rev().map(|p| (p, relative.clone())));
            if prefix.is_empty() {
                empty = Some((path, relative, meta));
            }
        }
        if self.paths.len() == before
            && let Some((path, name, meta)) = empty
        {
            self.add(path, name, &meta)?;
        }
        Ok(())
    }
}
impl Daemon {
    pub(super) fn conflicts(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let paths = strings(p, "local_paths")?;
        if boolean(p, "sync", false)? {
            self.events.synced(&self.state.sync_now()?);
        }
        let v = &self.state.vault;
        let parent = if let Some(id) = nonempty(p, "parent_id")? {
            self.directory(id)?;
            Some(id.to_owned())
        } else {
            v.resolve_dir_path(nonempty(p, "remote_dir")?.unwrap_or("/"))?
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
