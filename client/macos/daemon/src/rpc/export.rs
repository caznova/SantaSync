mod destination;
use super::{
    Daemon, TransferJob,
    explorer::{required, strings},
    jobs::Pacer,
};
use crate::{error::invalid, events::event};
use anyhow::Result;
use destination::Directory;
pub(super) use destination::PartialFile;
use serde_json::{Value, json};
use ssync_core::{Node, NodeKind, SortKey, SsyncError, Vault};
use ssync_writer::Progress;
use std::{path::Path, time::Instant};
use zeroize::Zeroizing;

struct Entry {
    node: Node,
    children: Vec<Entry>,
}
struct Export<'a> {
    vault: &'a Vault,
    job: &'a TransferJob,
    progress: Progress,
    partial: &'a PartialFile,
    created_dirs: u64,
}
impl Export<'_> {
    fn emit(&self, phase: &str, name: Option<&str>) {
        let p = &self.progress;
        event(
            "export_progress",
            json!({"job_id":self.job.id,"phase":phase,"files_done":p.files_done,"files_total":p.files_total,
            "bytes_done":p.bytes_done,"bytes_total":p.bytes_total,"bytes_per_second":p.bytes_per_second,"file_name":name,"message":null}),
        );
    }
    fn plan(&mut self, node: Node, ancestors: &mut Vec<String>) -> Result<Entry> {
        self.job.check()?;
        let name = node.name.as_str();
        if matches!(name, "" | "." | "..")
            || name.contains(['/', '\\', '\0'])
            || ancestors.len() >= 128
            || ancestors.contains(&node.id)
        {
            return Err(invalid());
        }
        let mut children = Vec::new();
        if node.kind == NodeKind::Dir {
            ancestors.push(node.id.clone());
            let mut offset: u32 = 0;
            loop {
                self.job.check()?;
                let page =
                    self.vault
                        .list_children(node.id.clone(), SortKey::Name, false, offset, 200)?;
                let count = page.len() as u32;
                for child in page {
                    children.push(self.plan(child, ancestors)?);
                }
                if count < 200 {
                    break;
                }
                offset = offset.checked_add(count).ok_or_else(invalid)?;
            }
            ancestors.pop();
        } else {
            self.progress.files_total += 1;
            self.progress.bytes_total = self
                .progress
                .bytes_total
                .checked_add(node.size)
                .ok_or_else(invalid)?;
        }
        Ok(Entry { node, children })
    }
    fn write(
        &mut self,
        parent: &Directory,
        entry: &Entry,
        pacer: &mut Pacer<'_>,
        start: Instant,
    ) -> Result<()> {
        self.job.check()?;
        let n = &entry.node;
        if n.kind == NodeKind::Dir {
            let dir = parent.subdir(&n.name, self.job)?;
            self.created_dirs += 1;
            for child in &entry.children {
                self.write(&dir, child, pacer, start)?;
            }
            return Ok(());
        }
        let reader = self.vault.open_file(n.id.clone())?;
        if reader.size()? != n.size {
            return Err(SsyncError::Cancelled.into());
        }
        let output = self.partial.create(parent, &n.name, self.job)?;
        let mut remaining = n.size;
        self.emit("exporting", Some(&n.name));
        loop {
            self.job.check()?;
            let chunk = Zeroizing::new(reader.read_next(256 * 1024)?);
            pacer.charge(chunk.len(), self.job)?;
            output.write(&chunk)?;
            self.job.check()?;
            let len = chunk.len() as u64;
            remaining = remaining.checked_sub(len).ok_or_else(invalid)?;
            self.progress.bytes_done += len;
            self.progress.bytes_per_second =
                self.progress.bytes_done as f64 / start.elapsed().as_secs_f64().max(0.001);
            if remaining == 0 {
                break;
            }
            if chunk.is_empty() {
                return Err(invalid());
            }
            self.emit("exporting", Some(&n.name));
        }
        output.finish(n.mtime_ms)?;
        self.progress.files_done += 1;
        self.emit("exporting", Some(&n.name));
        Ok(())
    }
}
impl Daemon {
    pub fn export_nodes(&self, p: &Value, job: &TransferJob) -> Result<Value> {
        let mut export = Export {
            vault: &self.state.vault,
            job,
            progress: Progress::default(),
            partial: &self.partial_export,
            created_dirs: 0,
        };
        export.emit("preparing", None);
        let result = (|| -> Result<()> {
            job.check()?;
            self.unlocked()?;
            let root = Directory::root(Path::new(required(p, "dest_dir")?), &self.state.dir)?;
            let mut entries = Vec::new();
            for id in strings(p, "ids")? {
                let node = self.state.vault.get_node(id.to_owned())?;
                entries.push(export.plan(node, &mut Vec::new())?);
            }
            export.emit("exporting", None);
            let start = Instant::now();
            let mut pacer = Pacer::new(&self.limits.download);
            for entry in entries {
                export.write(&root, &entry, &mut pacer, start)?;
            }
            job.finish()
        })();
        if let Err(error) = result {
            if job.check().is_err()
                || matches!(
                    error.downcast_ref::<SsyncError>(),
                    Some(SsyncError::Cancelled)
                )
            {
                export.emit("cancelled", None);
                return Err(SsyncError::Cancelled.into());
            }
            export.emit("failed", None);
            return Err(error);
        }
        export.emit("done", None);
        Ok(
            json!({"job_id":job.id,"exported_files":export.progress.files_done,"created_dirs":export.created_dirs,"bytes_written":export.progress.bytes_done}),
        )
    }
}
