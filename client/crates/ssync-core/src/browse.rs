use crate::{
    FolderStats, LocalState, Node, NodeKind, PinState, Result, SortKey, SsyncError, Vault, index,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use ssync_format::{Id, ROOT_ID};
use std::collections::HashSet;

pub(super) fn parse(id: &str) -> Result<Id> {
    let mut bytes = [0; 16];
    if id.bytes().any(|b| b.is_ascii_uppercase()) || hex::decode_to_slice(id, &mut bytes).is_err() {
        return Err(SsyncError::InvalidArgument(
            "expected 32 lowercase hex digits".into(),
        ));
    }
    Ok(bytes)
}
pub(super) fn kind(db: &Connection, id: &Id) -> Result<NodeKind> {
    if *id == ROOT_ID {
        return Ok(NodeKind::Dir);
    }
    if crate::history::is_in_trash_tree(db, id)? {
        return Err(SsyncError::NotFound);
    }
    match db
        .prepare_cached("SELECT kind FROM nodes WHERE id=? AND visible=1")?
        .query_row([id], |r| r.get::<_, i32>(0))
        .optional()?
    {
        Some(1) => Ok(NodeKind::Dir),
        Some(2) => Ok(NodeKind::File),
        None => Err(SsyncError::NotFound),
        _ => Err(index::corrupt("node kind")),
    }
}
pub(super) fn require(db: &Connection, id: &Id, k: NodeKind) -> Result<()> {
    if kind(db, id)? == k {
        Ok(())
    } else {
        Err(SsyncError::InvalidArgument(format!("expected {k:?}")))
    }
}
pub(super) const FIELDS: &str = "n.id,n.parent,n.name,n.display,n.kind,n.mtime,n.size,n.mime,n.width,n.height,
                      n.duration,n.taken,n.thumb IS NOT NULL,n.id IN (SELECT id FROM pins),n.covered,n.local_bytes";
pub(super) fn decode_node(r: &Row<'_>) -> rusqlite::Result<Node> {
    let kind = if r.get::<_, i32>(4)? == 1 {
        NodeKind::Dir
    } else {
        NodeKind::File
    };
    let size = r.get(6)?;
    let bytes: u64 = r.get(15)?;
    let local = match (kind, bytes) {
        (NodeKind::Dir, _) => LocalState::None,
        (_, b) if b == size => LocalState::Full,
        (_, 0) => LocalState::None,
        _ => LocalState::Partial,
    };
    let pin = if r.get(13)? {
        PinState::Pinned
    } else if r.get(14)? {
        PinState::Inherited
    } else {
        PinState::None
    };
    Ok(Node {
        id: hex::encode(r.get::<_, Id>(0)?),
        parent_id: hex::encode(r.get::<_, Id>(1)?),
        name: r.get(2)?,
        display_name: r.get(3)?,
        kind,
        size,
        mtime_ms: r.get(5)?,
        mime: r.get(7)?,
        width: r.get(8)?,
        height: r.get(9)?,
        duration_ms: r.get::<_, i64>(10)? as u64,
        taken_at_ms: r.get(11)?,
        has_thumb: r.get(12)?,
        pin,
        local,
    })
}
pub(super) fn node(db: &Connection, id: &Id) -> Result<Node> {
    if *id == ROOT_ID {
        return Ok(Node {
            id: hex::encode(id),
            parent_id: hex::encode(id),
            name: String::new(),
            display_name: String::new(),
            kind: NodeKind::Dir,
            size: 0,
            mtime_ms: 0,
            mime: String::new(),
            width: 0,
            height: 0,
            duration_ms: 0,
            taken_at_ms: 0,
            has_thumb: false,
            pin: if index::explicit(db, id)? {
                PinState::Pinned
            } else {
                PinState::None
            },
            local: LocalState::None,
        });
    }
    if crate::history::is_in_trash_tree(db, id)? {
        return Err(SsyncError::NotFound);
    }
    let sql = format!("SELECT {FIELDS} FROM nodes n WHERE n.id=? AND n.visible=1");
    db.prepare_cached(&sql)?
        .query_row([id], decode_node)
        .optional()?
        .ok_or(SsyncError::NotFound)
}

/// Nearest parent first; the implicit root is not a breadcrumb.
pub(super) fn ancestor_ids(
    db: &Connection,
    stop: &std::sync::atomic::AtomicBool,
    mut id: Id,
) -> Result<Vec<Id>> {
    kind(db, &id)?;
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut parent = db.prepare_cached("SELECT parent FROM nodes WHERE id=?")?;
    while id != ROOT_ID {
        crate::work::check(stop)?;
        if !visited.insert(id) {
            return Err(index::corrupt("cycle in ancestors"));
        }
        id = parent.query_row([id], |r| r.get(0))?;
        if id != ROOT_ID {
            out.push(id);
        }
    }
    Ok(out)
}

/// Stats for the visible subtree, including `id` if it is itself a file. The starting
/// directory is never counted. Count logical file bytes, not ciphertext overhead.
fn subtree(db: &Connection, id: &Id) -> Result<(FolderStats, u64)> {
    let trash = crate::history::trash_root_id();
    const SQL: &str = "WITH RECURSIVE tree(id,kind,size,bytes) AS (
            SELECT id,kind,size,local_bytes FROM nodes WHERE parent=?1 AND visible=1 AND id!=?2
            UNION ALL SELECT n.id,n.kind,n.size,n.local_bytes FROM tree t JOIN nodes n ON n.parent=t.id
                      WHERE t.kind=1 AND n.visible=1 AND n.id!=?2
        ), sizes AS (
            SELECT * FROM tree UNION ALL SELECT id,kind,size,local_bytes FROM nodes WHERE id=?1 AND kind=2 AND visible=1
        ) SELECT count(*) FILTER(WHERE kind=2), count(*) FILTER(WHERE kind=1), coalesce(sum(size),0),
                 coalesce(sum(bytes),0), count(*) FILTER(WHERE kind=2 AND bytes=size) FROM sizes";
    Ok(db.prepare_cached(SQL)?.query_row(params![id, trash], |r| {
        Ok((
            FolderStats {
                file_count: r.get(0)?,
                dir_count: r.get(1)?,
                total_bytes: r.get(2)?,
                local_bytes: r.get(3)?,
            },
            r.get(4)?,
        ))
    })?)
}
/// Each quoted trigram is a *necessary*, not sufficient, condition. Use both ends so
/// queries with a common prefix can still use a selective suffix. Limiting the optimization
/// bounds FTS expression depth; we always check every complete term in Rust.
fn candidate_filter(terms: &[&str]) -> Option<String> {
    let mut grams = Vec::new();
    for term in terms {
        let mut cs = term.chars();
        let (Some(a), Some(b), Some(c)) = (cs.next(), cs.next(), cs.next()) else {
            continue;
        };
        let mut rev = term.chars().rev();
        let (Some(z), Some(y), Some(x)) = (rev.next(), rev.next(), rev.next()) else {
            continue;
        };
        for g in [[a, b, c], [x, y, z]] {
            let literal = g.into_iter().collect::<String>().replace('"', "\"\"");
            let token = format!("\"{literal}\"");
            if !grams.contains(&token) {
                grams.push(token);
            }
        }
        if grams.len() >= 16 {
            break;
        }
    }
    if grams.is_empty() {
        None
    } else {
        Some(grams.join(" AND "))
    }
}
/// Resume with `next` on the same folder/query. Pages are live, not snapshots across syncs.
pub struct Page<C> {
    pub nodes: Vec<Node>,
    pub next: Option<C>,
}
pub struct ChildCursor(i32, String, String, Id);
pub struct SearchCursor(i64);

impl Vault {
    /// Match exactly the names printed in a listing, including literal/synthetic suffix collisions.
    pub fn lookup_children(&self, parent_id: &str, display: &str) -> Result<Vec<Node>> {
        let trash = crate::history::trash_root_id();
        self.query(|db, _| {
            let parent = parse(parent_id)?;
            require(db, &parent, NodeKind::Dir)?;
            Ok(db
            .prepare_cached(&format!(
                "SELECT {FIELDS} FROM nodes n WHERE visible=1 AND parent=?1 AND display=?2 AND n.id!=?3 LIMIT 2"
            ))?
            .query_map(params![parent, display, trash], decode_node)?
            .collect::<rusqlite::Result<_>>()?)
        })
    }
    /// The same order as ascending list_children(Name), with an indexed continuation key.
    pub fn children_after(
        &self,
        parent_id: &str,
        after: Option<ChildCursor>,
        limit: u32,
    ) -> Result<Page<ChildCursor>> {
        let trash = crate::history::trash_root_id();
        self.query(|db, _| {
            let parent = parse(parent_id)?;
            require(db, &parent, NodeKind::Dir)?;
            let ChildCursor(k, name, display, id) =
                after.unwrap_or_else(|| ChildCursor(0, String::new(), String::new(), ROOT_ID));
            let nodes: Vec<Node> = db
                .prepare_cached(&format!(
                    "SELECT {FIELDS} FROM nodes n WHERE visible=1 AND parent=?1 AND n.id!=?7
            AND (kind,name,display,id)>(?2,?3,?4,?5) ORDER BY kind,name,display,id LIMIT ?6"
                ))?
                .query_map(params![parent, k, name, display, id, limit, trash], decode_node)?
                .collect::<rusqlite::Result<_>>()?;
            let next = if let Some(n) = nodes.last().filter(|_| nodes.len() == limit as usize) {
                Some(ChildCursor(
                    if n.kind == NodeKind::Dir { 1 } else { 2 },
                    n.name.clone(),
                    n.display_name.clone(),
                    parse(&n.id)?,
                ))
            } else {
                None
            };
            Ok(Page { nodes, next })
        })
    }
    pub fn get_node(&self, id: String) -> Result<Node> {
        self.point_query(|db, _| node(db, &parse(&id)?))
    }
    pub fn list_children(
        &self,
        parent_id: String,
        sort: SortKey,
        descending: bool,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<Node>> {
        let trash = crate::history::trash_root_id();
        self.query(|db, _| {
            let parent = parse(&parent_id)?;
            require(db, &parent, NodeKind::Dir)?;
            let key = match sort {
                SortKey::Name => "name",
                SortKey::Mtime => "mtime",
                SortKey::Size => "size",
                SortKey::TakenAt => "taken",
            };
            let direction = if descending { "DESC" } else { "ASC" };
            let sql = format!(
                "SELECT {FIELDS} FROM nodes n WHERE visible=1 AND parent=?1 AND n.id!=?4
                           ORDER BY kind,{key} {direction},display,id LIMIT ?2 OFFSET ?3"
            );
            Ok(db
                .prepare_cached(&sql)?
                .query_map(params![parent, limit, offset, trash], decode_node)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }
    pub fn child_count(&self, parent_id: String) -> Result<u64> {
        let trash = crate::history::trash_root_id();
        self.query(|db, _| {
            let parent = parse(&parent_id)?;
            require(db, &parent, NodeKind::Dir)?;
            Ok(db
                .prepare_cached("SELECT count(*) FROM nodes WHERE parent=?1 AND visible=1 AND id!=?2")?
                .query_row(params![parent, trash], |r| r.get(0))?)
        })
    }
    pub fn ancestors(&self, id: String) -> Result<Vec<Node>> {
        self.query(|db, stop| {
            ancestor_ids(db, stop, parse(&id)?)?
                .into_iter()
                .rev()
                .map(|id| node(db, &id))
                .collect()
        })
    }
    pub fn folder_stats(&self, id: String) -> Result<FolderStats> {
        self.query(|db, _| {
            let id = parse(&id)?;
            require(db, &id, NodeKind::Dir)?;
            Ok(subtree(db, &id)?.0)
        })
    }
    pub fn search(&self, query: String, offset: u32, limit: u32) -> Result<Vec<Node>> {
        Ok(self.search_page(&query, None, offset, limit)?.nodes)
    }
    pub fn search_after(
        &self,
        query: &str,
        after: Option<SearchCursor>,
        limit: u32,
    ) -> Result<Page<SearchCursor>> {
        self.search_page(query, after, 0, limit)
    }
    fn search_page(
        &self,
        query: &str,
        after: Option<SearchCursor>,
        offset: u32,
        limit: u32,
    ) -> Result<Page<SearchCursor>> {
        self.query(|db,_| {
        if limit == 0 || query.contains('\0') {
            return Ok(Page {
                nodes: vec![],
                next: None,
            });
        }
        let folded = index::fold(query);
        let terms: Vec<_> = folded.split_whitespace().collect();
        let filter = candidate_filter(&terms);
        let sql = if filter.is_some() {
            "SELECT n.id,n.folded,names.rowid FROM names JOIN nodes n ON n.rowid=names.rowid WHERE names.rowid>?1 AND names MATCH ?2 AND n.visible=1 ORDER BY names.rowid"
        } else {
            "SELECT id,folded,rowid FROM nodes WHERE rowid>?1 AND visible=1 ORDER BY rowid"
        };
        let mut stmt = db.prepare_cached(sql)?;
        let start = after.map_or(0, |c| c.0);
        let mut rows = if let Some(filter) = filter {
            stmt.query(params![start, filter])?
        } else {
            stmt.query([start])?
        };
        let mut next = None;
        let mut skip = offset;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let name = r
                .get_ref(1)?
                .as_str()
                .map_err(|_| index::corrupt("indexed name"))?;
            if !terms.iter().all(|t| name.contains(t)) {
                continue;
            }
            let cand_id: Id = r.get(0)?;
            if crate::history::is_in_trash_tree(db, &cand_id)? {
                continue;
            }
            if skip > 0 {
                skip -= 1;
                continue;
            }
            out.push(node(db, &cand_id)?);
            if out.len() == limit as usize {
                next = Some(SearchCursor(r.get(2)?));
                break;
            }
        }
        Ok(Page { nodes: out, next })
        })
    }
}
