use super::{
    Daemon, boolean, browse,
    explorer::{Mutation, id, nonempty, normalize, optional, required},
    jobs::{Pacer, TransferJob},
    media,
    preflight::{basename, local_path, mtime},
};
use crate::{commit, error::invalid, events::file_progress};
use anyhow::Result;
use serde_json::{Value, json};
use ssync_core::{NodeKind, ROOT_ID, SsyncError};
use ssync_format::random_id;
use ssync_writer::Progress;
use std::{fs::File, io::Read, os::unix::fs::MetadataExt, path::Path};
use zeroize::Zeroizing;

fn segments(path: &str) -> Result<Vec<String>> {
    path.split('/').map(normalize).collect()
}
fn open(path: &Path, private: &Path) -> Result<File> {
    use rustix::fs::{Mode, OFlags, open};
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    let file = File::from(fd);
    let resolved = path.canonicalize()?;
    let actual = file.metadata()?;
    let named = resolved.symlink_metadata()?;
    if resolved.starts_with(private)
        || (actual.dev(), actual.ino()) != (named.dev(), named.ino())
        || !(actual.is_file() || actual.is_dir())
    {
        return Err(invalid());
    }
    Ok(file)
}
impl Daemon {
    pub fn upload_file(&self, p: &Value, job: &TransferJob) -> Result<Value> {
        self.unlocked()?;
        self.check_upload_admission()?;
        let path = local_path(required(p, "local_path")?)?;
        let mut parts = match optional(p, "relative_path")? {
            Some(s) => segments(s)?,
            None => vec![basename(&path)?],
        };
        let name = parts.pop().ok_or_else(invalid)?;
        let policy = optional(p, "conflict_policy")?.unwrap_or("keep_both");
        if !matches!(policy, "keep_both" | "overwrite" | "skip") {
            return Err(invalid());
        }
        let thumbs = boolean(p, "thumbnails", true)?;
        let mut progress = Progress {
            files_total: 1,
            ..Default::default()
        };
        let emit = |phase, p: &Progress| file_progress(&job.id, phase, p, Some(&name));
        let result = (|| -> Result<Value> {
            job.check()?;
            self.unlocked()?;
            let mut file = open(&path, &self.state.dir)?;
            let meta = file.metadata()?;
            progress.bytes_total = if meta.is_file() { meta.len() } else { 0 };
            emit("preparing", &progress);
            let mut tx = Mutation::new(self)?;
            let mut parent = if let Some(pid) = nonempty(p, "parent_id")? {
                self.directory(pid)?;
                pid.to_owned()
            } else {
                let remote = nonempty(p, "remote_dir")?
                    .unwrap_or("/")
                    .strip_prefix('/')
                    .ok_or_else(invalid)?;
                if !remote.is_empty() {
                    let mut dirs = segments(remote.strip_suffix('/').unwrap_or(remote))?;
                    dirs.append(&mut parts);
                    parts = dirs;
                }
                ROOT_ID.to_owned()
            };
            let v = &self.state.vault;
            let skipped = |existing, head| -> Result<_> {
                job.finish()?;
                Ok(
                    json!({"job_id":job.id,"status":"skipped","node":browse::node(existing),"head_seq":head}),
                )
            };
            for dir in parts {
                job.check()?;
                parent = match v.lookup_exact_children(&parent, &dir)?.into_iter().next() {
                    Some(n) if n.kind == NodeKind::Dir => n.id,
                    Some(n) if policy == "skip" => return skipped(n, tx.head),
                    Some(_) => return Err(invalid()),
                    None => {
                        tx.put(commit::put(random_id()?, id(&parent)?, dir, None), || {
                            job.check()
                        })?
                        .id
                    }
                };
            }
            job.check()?;
            let existing = v.lookup_exact_children(&parent, &name)?.into_iter().next();
            let mut node = commit::put(random_id()?, id(&parent)?, name.clone(), None);
            let mut status = "uploaded";
            if let Some(n) = existing {
                if policy == "skip"
                    || (policy == "overwrite" && meta.is_dir() && n.kind == NodeKind::Dir)
                {
                    return skipped(n, tx.head);
                }
                if policy == "overwrite" {
                    if meta.is_dir() || n.kind == NodeKind::Dir {
                        return Err(invalid());
                    }
                    let src = v.node_source(&n.id)?;
                    node.id = src.id.to_vec();
                    node.parent_id = src.parent_id.to_vec();
                    node.base_seq = src.seq;
                    status = "overwritten";
                }
            }
            node.mtime_ms = mtime(&meta);
            if meta.is_file() {
                let mut pacer = Pacer::new(&self.limits.upload);
                let mut info = commit::upload_chunks(
                    &tx.c,
                    meta.len(),
                    |_, len| {
                        pacer.charge(len, job)?;
                        let mut buf = Zeroizing::new(vec![0; len]);
                        file.read_exact(&mut buf)?;
                        Ok(buf)
                    },
                    || job.check(),
                    |p| {
                        progress.clone_from(p);
                        emit("uploading", p);
                    },
                )?;
                media::attach(&tx.c, &mut info, &mut file, &path, &name, thumbs, job)?;
                let after = file.metadata()?;
                if meta.len() != after.len()
                    || meta.modified()? != after.modified()?
                    || (meta.ctime(), meta.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
                {
                    return Err(SsyncError::Cancelled.into());
                }
                node.file = Some(info);
                node.kind = ssync_format::NodeKind::File as i32;
            }
            emit("committing", &progress);
            let node = tx.put(node, || job.finish())?;
            Ok(
                json!({"job_id":job.id,"status":status,"node":browse::node(node),"head_seq":tx.head}),
            )
        })();
        self.upload_cooldown.observe(&result);
        match &result {
            Ok(_) => {
                progress.files_done = 1;
                emit("done", &progress);
            }
            Err(_) if job.check().is_err() => {
                emit("cancelled", &progress);
                return Err(SsyncError::Cancelled.into());
            }
            Err(e) if matches!(e.downcast_ref::<SsyncError>(), Some(SsyncError::Cancelled)) => {
                emit("cancelled", &progress)
            }
            Err(_) => emit("failed", &progress),
        }
        result
    }
}
