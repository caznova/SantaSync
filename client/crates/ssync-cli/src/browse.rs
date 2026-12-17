use anyhow::{Context, Result, ensure};
use ssync_core::{Node, NodeKind, Page, ROOT_ID, Vault};
use std::io::{self, BufWriter, Write};
use unicode_normalization::UnicodeNormalization;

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
