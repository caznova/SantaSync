use anyhow::{Context, Result, bail, ensure};
use ssync_core::{Node, NodeKind, NodeLifecycle, Page, ROOT_ID, Vault};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use unicode_normalization::UnicodeNormalization;

use crate::cli::{TrashAction, VersionsAction};
use crate::ui::Ui;

const PAGE: u32 = 1024;

fn pages<C>(
    mut fetch: impl FnMut(Option<C>, u32) -> ssync_core::Result<Page<C>>,
    mut visit: impl FnMut(Node) -> Result<()>,
) -> Result<()> {
    let mut cursor = None;
    loop {
        let page = fetch(cursor, PAGE)?;
        for n in page.nodes {
            visit(n)?;
        }
        cursor = page.next;
        if cursor.is_none() {
            return Ok(());
        }
    }
}

pub fn children(v: &Vault, id: &str, visit: impl FnMut(Node) -> Result<()>) -> Result<()> {
    pages(|c, l| v.children_after(id, c, l), visit)
}

pub fn resolve(v: &Vault, path: &str) -> Result<Node> {
    ensure!(path.starts_with('/'), "remote path must start with /");
    let mut node = v.get_node(ROOT_ID.into())?;
    for part in path.split('/').filter(|p| !p.is_empty()) {
        ensure!(part != "." && part != "..", "invalid remote path component");
        let name: String = part.nfc().collect(); // display suffixes may exceed the stored-name byte limit
        let mut found = v.lookup_children(&node.id, &name)?;
        ensure!(found.len() <= 1, "ambiguous remote path: {path}");
        node = found
            .pop()
            .with_context(|| format!("remote path not found: {path}"))?;
    }
    Ok(node)
}

pub fn ls(v: &Vault, path: &str, long: bool, ui: &Ui) -> Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    children(v, &resolve(v, path)?.id, |n| {
        let name = ui.field(&n.display_name);
        if long {
            let kind = if n.kind == NodeKind::Dir {
                "dir"
            } else {
                "file"
            };
            writeln!(out, "{kind}\t{}\t{}\t{name}", n.size, n.mtime_ms)?;
        } else {
            writeln!(out, "{name}")?;
        }
        Ok(())
    })?;
    Ok(out.flush()?)
}

pub fn find(v: &Vault, query: &str, ui: &Ui) -> Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    pages(
        |c, l| v.search_after(query, c, l),
        |n| {
            let mut path = String::new();
            for ancestor in v.ancestors(n.id)? {
                path.push('/');
                path.push_str(&ancestor.display_name);
            }
            path.push('/');
            path.push_str(&n.display_name);
            writeln!(out, "{}", ui.field(&path))?;
            Ok(())
        },
    )?;
    Ok(out.flush()?)
}

fn is_hex32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn resolve_trash_targets(v: &Vault, targets: &[String]) -> Result<Vec<String>> {
    let mut all_trash = Vec::new();
    let mut offset = 0u32;
    loop {
        let page = v.list_trash(offset, 500)?;
        if page.is_empty() {
            break;
        }
        offset += page.len() as u32;
        all_trash.extend(page);
    }
    let mut ids = Vec::with_capacity(targets.len());
    for target in targets {
        if is_hex32(target) {
            ids.push(target.clone());
            continue;
        }
        let trimmed: String = target.trim_matches('/').nfc().collect();
        ensure!(!trimmed.is_empty(), "trash item not found: {target}");
        let matched: Vec<_> = if let Some((parent_part, leaf)) = trimmed.rsplit_once('/') {
            let expected_parent = format!("/{parent_part}");
            all_trash
                .iter()
                .filter(|item| {
                    item.original_parent_path == expected_parent
                        && (item.node.display_name == leaf || item.node.name == leaf)
                })
                .collect()
        } else if target.starts_with('/') {
            all_trash
                .iter()
                .filter(|item| {
                    item.original_parent_path == "/"
                        && (item.node.display_name == trimmed || item.node.name == trimmed)
                })
                .collect()
        } else {
            all_trash
                .iter()
                .filter(|item| item.node.display_name == trimmed || item.node.name == trimmed)
                .collect()
        };
        match matched.as_slice() {
            [one] => ids.push(one.node.id.clone()),
            [] => bail!("trash item not found: {target}"),
            _ => bail!("ambiguous trash item name (specify 32-hex node ID or /path/name): {target}"),
        }
    }
    Ok(ids)
}

fn resolve_target_id(v: &Vault, target: &str) -> Result<String> {
    if is_hex32(target) {
        return Ok(target.to_owned());
    }
    Ok(resolve(v, target)?.id)
}

pub fn trash(v: &Vault, action: Option<TrashAction>, ui: &Ui) -> Result<()> {
    match action.unwrap_or(TrashAction::Ls) {
        TrashAction::Ls => {
            let mut out = BufWriter::new(io::stdout().lock());
            let mut offset = 0u32;
            loop {
                let items = v.list_trash(offset, 256)?;
                if items.is_empty() {
                    break;
                }
                offset += items.len() as u32;
                for item in items {
                    let kind = if item.node.kind == NodeKind::Dir {
                        "dir"
                    } else {
                        "file"
                    };
                    writeln!(
                        out,
                        "{}\t{kind}\t{}\t{}\t{}\t{}",
                        item.node.id,
                        item.node.size,
                        item.trashed_seq,
                        ui.field(&item.original_parent_path),
                        ui.field(&item.node.display_name)
                    )?;
                }
            }
            out.flush()?;
            Ok(())
        }
        TrashAction::Put { remote_paths } => {
            let ids = remote_paths
                .iter()
                .map(|p| Ok(resolve(v, p)?.id))
                .collect::<Result<Vec<_>>>()?;
            let moved = v.trash_nodes(ids)?;
            println!("trashed={moved}");
            Ok(())
        }
        TrashAction::Restore { targets } => {
            let ids = resolve_trash_targets(v, &targets)?;
            let restored = v.restore_trash_nodes(ids)?;
            for node in restored {
                println!("restored id={} name={}", node.id, ui.field(&node.display_name));
            }
            Ok(())
        }
        TrashAction::Rm { targets } => {
            let ids = resolve_trash_targets(v, &targets)?;
            let purged = v.purge_trash_nodes(ids)?;
            println!("purged={purged}");
            Ok(())
        }
        TrashAction::Empty => {
            let purged = v.empty_trash()?;
            println!("emptied={purged}");
            Ok(())
        }
    }
}

pub fn versions(v: &Vault, action: VersionsAction, ui: &Ui) -> Result<()> {
    match action {
        VersionsAction::Ls { target } => {
            let id = resolve_target_id(v, &target)?;
            let list = v.list_node_versions(id)?;
            let mut out = BufWriter::new(io::stdout().lock());
            for ver in list {
                let state = match (ver.is_current_head, ver.lifecycle) {
                    (true, _) => "head",
                    (false, NodeLifecycle::Live) => "history",
                    (false, NodeLifecycle::Trashed) => "trashed",
                    (false, NodeLifecycle::Purged) => "purged",
                };
                let kind = if ver.kind == NodeKind::Dir {
                    "dir"
                } else {
                    "file"
                };
                writeln!(
                    out,
                    "ver_seq={}\tstate={state}\tkind={kind}\tsize={}\tmtime_ms={}\tcreated_ms={}\tdevice={}\tpath={}\tname={}",
                    ver.version_seq,
                    ver.size,
                    ver.mtime_ms,
                    ver.created_at_ms,
                    ui.field(&ver.device_name),
                    ui.field(&ver.parent_path),
                    ui.field(&ver.name),
                )?;
            }
            out.flush()?;
            Ok(())
        }
        VersionsAction::Deleted { parent, query } => {
            let (parent_id, deleted_parent_path) = resolve_deleted_parent_filter(v, parent)?;
            let mut out = BufWriter::new(io::stdout().lock());
            let mut offset = 0u32;
            loop {
                let items = v.list_deleted_nodes(parent_id.clone(), query.clone(), offset, 256)?;
                if items.is_empty() {
                    break;
                }
                offset += items.len() as u32;
                for d in items {
                    if let Some(ref expected_path) = deleted_parent_path
                        && &d.original_parent_path != expected_path
                    {
                        continue;
                    }
                    let kind = if d.kind == NodeKind::Dir { "dir" } else { "file" };
                    writeln!(
                        out,
                        "{}\t{kind}\tsize={}\tdeleted_seq={}\tversions={}\tfrom={}\tname={}",
                        d.id,
                        d.size,
                        d.deleted_seq,
                        d.version_count,
                        ui.field(&d.original_parent_path),
                        ui.field(&d.name),
                    )?;
                }
            }
            out.flush()?;
            Ok(())
        }
        VersionsAction::Restore {
            target,
            version_seq,
        } => {
            let id = resolve_target_id(v, &target)?;
            let node = v.restore_node_version(id, version_seq)?;
            println!(
                "restored_head id={} name={} size={}",
                node.id,
                ui.field(&node.display_name),
                node.size
            );
            Ok(())
        }
        VersionsAction::Get {
            target,
            version_seq,
            local_path,
        } => export_version_path(v, &target, version_seq, &local_path, ui),
        VersionsAction::Limit { max_versions } => {
            if let Some(limit) = max_versions {
                v.set_version_history_limit(limit)?;
            }
            println!("max_versions={}", v.version_history_limit()?);
            Ok(())
        }
    }
}

fn resolve_deleted_parent_filter(
    v: &Vault,
    parent: Option<String>,
) -> Result<(Option<String>, Option<String>)> {
    match parent {
        None => Ok((None, None)),
        Some(p) if is_hex32(&p) => Ok((Some(p), None)),
        Some(p) => match resolve(v, &p) {
            Ok(node) => Ok((Some(node.id), None)),
            Err(_) => {
                ensure!(
                    p.starts_with('/'),
                    "remote path must start with / or be a 32-hex ID"
                );
                let mut parts = Vec::new();
                for part in p.split('/').filter(|s| !s.is_empty()) {
                    ensure!(part != "." && part != "..", "invalid remote path component");
                    parts.push(part.nfc().collect::<String>());
                }
                let norm_path = if parts.is_empty() {
                    "/".to_owned()
                } else {
                    format!("/{}", parts.join("/"))
                };
                Ok((None, Some(norm_path)))
            }
        },
    }
}

fn export_version_path(
    v: &Vault,
    target: &str,
    version_seq: u64,
    local_path: &Path,
    ui: &Ui,
) -> Result<()> {
    let id = resolve_target_id(v, target)?;
    let dest = crate::state::utf8(local_path)?;
    v.export_node_version(id.clone(), version_seq, dest)?;
    println!(
        "exported id={} version_seq={} dest={}",
        id,
        version_seq,
        ui.field(&local_path.display().to_string())
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssync_core::{ByteSource, CancelToken, ConflictPolicy, TransferProgress, UploadRequest};
    use ssync_net::MemoryRemote;

    struct MemBytes(Vec<u8>);
    impl ByteSource for MemBytes {
        fn len(&self) -> ssync_core::Result<u64> {
            Ok(self.0.len() as u64)
        }
        fn read(&self, offset: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
            let s = (offset as usize).min(self.0.len());
            let e = s.saturating_add(len as usize).min(self.0.len());
            Ok(self.0[s..e].to_vec())
        }
    }
    struct Noop;
    impl TransferProgress for Noop {
        fn on_progress(&self, _: u64, _: u64) {}
    }

    fn put_file(v: &Vault, parent: &str, name: &str, data: &[u8]) -> Node {
        v.upload_stream(
            UploadRequest {
                parent_id: parent.to_owned(),
                name: name.to_owned(),
                mime: "text/plain".into(),
                size: data.len() as u64,
                mtime_ms: 1000,
                taken_at_ms: 0,
                width: 0,
                height: 0,
                duration_ms: 0,
                thumb: None,
                conflict_policy: ConflictPolicy::Overwrite,
            },
            &MemBytes(data.to_vec()),
            &Noop,
            &CancelToken::new(),
        )
        .unwrap()
        .node
    }

    #[test]
    fn trash_target_resolution_disambiguates_paths_and_deleted_parent_accepts_purged_paths() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().display().to_string();
        let v = Vault::open_with_remote(p.clone(), p, Box::new(MemoryRemote::new())).unwrap();
        v.create_vault("memory".into(), "tok".into(), "CLI".into(), "pw".into())
            .unwrap();

        let dir_a = v.create_folder(ROOT_ID.into(), "Alpha".into()).unwrap();
        let dir_b = v.create_folder(ROOT_ID.into(), "Beta".into()).unwrap();
        let f_a = put_file(&v, &dir_a.id, "dup.txt", b"a");
        let f_b = put_file(&v, &dir_b.id, "dup.txt", b"b");
        let f_only = put_file(&v, &dir_a.id, "unique.txt", b"u");
        v.trash_nodes(vec![f_a.id.clone(), f_b.id.clone(), f_only.id.clone()])
            .unwrap();

        // Bare name works when unique, errors when ambiguous.
        assert_eq!(
            resolve_trash_targets(&v, &["unique.txt".into()]).unwrap(),
            vec![f_only.id.clone()]
        );
        assert!(resolve_trash_targets(&v, &["dup.txt".into()]).is_err());

        // Root-anchored `/unique.txt` must NOT match `/Alpha/unique.txt`.
        assert!(resolve_trash_targets(&v, &["/unique.txt".into()]).is_err());

        // Full `/Parent/Name` disambiguates same-named trash items cleanly.
        assert_eq!(
            resolve_trash_targets(&v, &["/Alpha/dup.txt".into(), "/Beta/dup.txt".into()]).unwrap(),
            vec![f_a.id, f_b.id]
        );

        // Live folder resolves to `parent_id`, while a purged folder path resolves to `deleted_parent_path`.
        assert_eq!(
            resolve_deleted_parent_filter(&v, Some("/Alpha".into())).unwrap(),
            (Some(dir_a.id.clone()), None)
        );
        v.delete_nodes(vec![dir_a.id]).unwrap();
        assert_eq!(
            resolve_deleted_parent_filter(&v, Some("/Alpha/".into())).unwrap(),
            (None, Some("/Alpha".into()))
        );
        assert!(resolve_deleted_parent_filter(&v, Some("relative/path".into())).is_err());
    }
}
