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
        let norm: String = target.trim_start_matches('/').nfc().collect();
        let matched: Vec<_> = all_trash
            .iter()
            .filter(|item| item.node.display_name == norm || item.node.name == norm)
            .collect();
        match matched.as_slice() {
            [one] => ids.push(one.node.id.clone()),
            [] => bail!("trash item not found: {target}"),
            _ => bail!("ambiguous trash item name (specify 32-hex node ID): {target}"),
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
            let parent_id = match parent {
                Some(p) => Some(resolve(v, &p)?.id),
                None => None,
            };
            let mut out = BufWriter::new(io::stdout().lock());
            let mut offset = 0u32;
            loop {
                let items = v.list_deleted_nodes(parent_id.clone(), query.clone(), offset, 256)?;
                if items.is_empty() {
                    break;
                }
                offset += items.len() as u32;
                for d in items {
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
