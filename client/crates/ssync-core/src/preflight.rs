//! Local index snapshots for planning uploads and constructing log operations.
use crate::{Node, NodeKind, Result, SsyncError, Vault, browse, index, query::Live, work};
use rusqlite::{Connection, OptionalExtension, params};
use ssync_format::{Id, LogKey, ROOT_ID, record::FileInfo};
use std::collections::{HashMap, hash_map::Entry};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadCandidate {
    pub relative_path: String,
    pub kind: NodeKind,
    pub size: u64,
    pub mtime_ms: i64,
    pub content_hash: Option<[u8; 32]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    SameName,
    KindMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadConflict {
    pub index: usize,
    pub relative_path: String,
    pub conflict_kind: ConflictKind,
    pub existing_node: Node,
    pub likely_identical: bool,
}

/// A visible node at `seq`, suitable for use as a mutation's `base_seq`.
/// The caller owns any decoded file key; `FileInfo` redacts it in Debug and erases it on drop.
#[derive(Debug, Clone)]
pub struct NodeSource {
    pub id: Id,
    pub parent_id: Id,
    pub name: String,
    pub kind: NodeKind,
    pub mtime_ms: i64,
    pub seq: u64,
    pub file: Option<FileInfo>,
}

pub(super) fn normalize(name: &str) -> Result<String> {
    ssync_format::normalize_name(name).map_err(|e| SsyncError::InvalidArgument(e.to_string()))
}

pub(super) fn check_not_reserved(parent: Id, name: &str) -> Result<()> {
    if parent == ROOT_ID && name == crate::history::TRASH_DIR_NAME {
        return Err(SsyncError::InvalidArgument(
            "reserved vault container name".into(),
        ));
    }
    Ok(())
}

fn segments(path: &str) -> Result<Vec<String>> {
    // Validate the whole path, even when an early segment is absent or a file.
    path.split('/').map(normalize).collect()
}

pub(super) fn exact_children(
    db: &Connection,
    parent: Id,
    name: &str,
    limit: i64,
) -> Result<Vec<Node>> {
    let trash = crate::history::trash_root_id();
    let sql = format!(
        "SELECT {} FROM nodes n WHERE removed=0 AND visible=1 AND parent=?1 AND name=?2 AND n.id!=?4 ORDER BY created DESC, id DESC LIMIT ?3",
        browse::FIELDS
    );
    Ok(db
        .prepare_cached(&sql)?
        .query_map(params![parent, name, limit, trash], browse::decode_node)?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn base(db: &Connection, id: Id) -> Result<(NodeSource, Option<u64>, Option<usize>)> {
    if crate::history::is_in_trash_tree(db, &id)? {
        return Err(SsyncError::NotFound);
    }
    db.prepare_cached(
        "SELECT parent, name, kind, mtime, seq, src, op FROM nodes WHERE id=? AND visible=1",
    )?
    .query_row([id], |r| {
        Ok((
            NodeSource {
                id,
                parent_id: r.get(0)?,
                name: r.get(1)?,
                kind: if r.get::<_, i32>(2)? == 1 {
                    NodeKind::Dir
                } else {
                    NodeKind::File
                },
                mtime_ms: r.get(3)?,
                seq: r.get(4)?,
                file: None,
            },
            r.get::<_, Option<u64>>(5)?,
            r.get::<_, Option<usize>>(6)?,
        ))
    })
    .optional()?
    .ok_or(SsyncError::NotFound)
}

pub(super) fn source(
    db: &Connection,
    keys: &(LogKey, Id),
    frames: &index::Sources,
    id: Id,
) -> Result<NodeSource> {
    let (mut node, src, op) = base(db, id)?;
    if node.kind == NodeKind::File {
        // Conflict copies have their own node sequence but refer to the original source op.
        let (src, op) = src
            .zip(op)
            .ok_or_else(|| index::corrupt("missing file source"))?;
        node.file = Some(frames.file(db, &keys.0, &keys.1, src, op)?);
    }
    Ok(node)
}

impl Vault {
    fn source_keys(&self) -> Result<Live<(LogKey, Id)>> {
        let g = self.unlocked()?;
        Ok(g.queries
            .track((g.master()?.log_key(), *g.header()?.vault_id())))
    }

    /// Read the mutation base and (for files) the authenticated payload in one snapshot.
    pub fn node_source(&self, id: &str) -> Result<NodeSource> {
        let keys = self.source_keys()?;
        let id = browse::parse(id)?;
        if id == ROOT_ID {
            return Err(SsyncError::InvalidArgument(
                "cannot mutate root folder".into(),
            ));
        }
        self.point_query(|db, _| source(db, &keys, &index::Sources::default(), id))
    }

    /// Match stored names, not display suffixes. The most recently created match is first.
    pub fn lookup_exact_children(&self, parent_id: &str, name: &str) -> Result<Vec<Node>> {
        self.query(|db, _| {
            let parent = browse::parse(parent_id)?;
            browse::require(db, &parent, NodeKind::Dir)?;
            exact_children(db, parent, &normalize(name)?, -1)
        })
    }

    /// Resolve an absolute vault path by exact normalized name, newest sibling first.
    pub fn resolve_dir_path(&self, remote_dir: &str) -> Result<Option<String>> {
        self.query(|db, stop| {
            let path = remote_dir.strip_prefix('/').ok_or_else(|| {
                SsyncError::InvalidArgument("expected an absolute directory path".into())
            })?;
            let mut parent = ROOT_ID;
            if !path.is_empty() {
                for name in segments(path.strip_suffix('/').unwrap_or(path))? {
                    work::check(stop)?;
                    let Some(node) = exact_children(db, parent, &name, 1)?.pop() else {
                        return Ok(None);
                    };
                    if node.kind == NodeKind::File {
                        return Err(SsyncError::InvalidArgument("path segment is a file".into()));
                    }
                    parent = browse::parse(&node.id)?;
                }
            }
            Ok(Some(hex::encode(parent)))
        })
    }

    /// Compare candidates with a single local index snapshot. A missing parent means no conflict;
    /// a file in the middle of a candidate path conflicts with the required directory there.
    pub fn check_upload_conflicts(
        &self,
        parent_id: &str,
        candidates: &[UploadCandidate],
    ) -> Result<Vec<UploadConflict>> {
        let keys = self.source_keys()?;
        self.query(|db, stop| {
            let start = browse::parse(parent_id)?;
            browse::require(db, &start, NodeKind::Dir)?;
            let frames = index::Sources::default();
            let mut cache = HashMap::new();
            let mut conflicts = Vec::new();
            for (index, candidate) in candidates.iter().enumerate() {
                let names = segments(&candidate.relative_path)?;
                let mut parent = start;
                for (depth, name) in names.iter().enumerate() {
                    work::check(stop)?;
                    check_not_reserved(parent, name)?;
                    let hit = match cache.entry((parent, name.clone())) {
                        Entry::Occupied(e) => e.into_mut(),
                        Entry::Vacant(e) => e.insert(exact_children(db, parent, name, 1)?.pop()),
                    };
                    let Some(existing) = hit.as_ref() else { break };
                    let leaf = depth + 1 == names.len();
                    if !leaf && existing.kind == NodeKind::Dir {
                        parent = browse::parse(&existing.id)?;
                        continue;
                    }
                    let same_kind = leaf && existing.kind == candidate.kind;
                    let likely_identical = if !same_kind || existing.kind != NodeKind::File {
                        false
                    } else if let Some(hash) = candidate.content_hash {
                        source(db, &keys, &frames, browse::parse(&existing.id)?)?
                            .file
                            .ok_or_else(|| index::corrupt("missing file info"))?
                            .content_hash
                            .as_slice()
                            == hash.as_slice()
                    } else {
                        existing.size == candidate.size && existing.mtime_ms == candidate.mtime_ms
                    };
                    conflicts.push(UploadConflict {
                        index,
                        relative_path: names.join("/"),
                        conflict_kind: if same_kind {
                            ConflictKind::SameName
                        } else {
                            ConflictKind::KindMismatch
                        },
                        existing_node: existing.clone(),
                        likely_identical,
                    });
                    break;
                }
            }
            Ok(conflicts)
        })
    }

    /// Inclusive of the candidate itself. The implicit root contains every visible node.
    pub fn is_descendant(&self, ancestor_id: &str, candidate_id: &str) -> Result<bool> {
        self.query(|db, stop| {
            let ancestor = browse::parse(ancestor_id)?;
            let candidate = browse::parse(candidate_id)?;
            browse::kind(db, &ancestor)?;
            let parents = browse::ancestor_ids(db, stop, candidate)?;
            Ok(ancestor == ROOT_ID || ancestor == candidate || parents.contains(&ancestor))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ROOT_ID as ROOT;
    use ssync_format::{self as fmt, LogRecord, Op, PutNode, VaultHeader};
    use ssync_net::{MemoryRemote, Remote};

    const DIR: Id = [1; 16];
    const FILE: Id = [2; 16];
    const NAME: &str = "caf\u{e9}";
    const NFD: &str = "cafe\u{301}";

    struct Fixture {
        v: Vault,
        remote: MemoryRemote,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().display().to_string();
            let remote = MemoryRemote::new();
            let (header, _, recovery) = VaultHeader::create("test").unwrap();
            remote.create_vault(&header.to_json().unwrap()).unwrap();
            let v = Vault::open_with_remote(path.clone(), path, Box::new(remote.clone())).unwrap();
            v.configure("memory".into(), "token".into(), "device".into())
                .unwrap();
            v.unlock_with_recovery_key(recovery.to_text().to_string())
                .unwrap();
            Self {
                v,
                remote,
                _dir: dir,
            }
        }

        fn apply(&self, ops: Vec<Op>) -> u64 {
            let seq = self.remote.log_head().unwrap() + 1;
            let rec = LogRecord {
                device_id: vec![42; 16],
                device_counter: seq,
                ops,
                ..Default::default()
            };
            let rid = fmt::random_id().unwrap();
            let keys = self.v.source_keys().unwrap();
            let frame = fmt::seal_record(&keys.0, &keys.1, &rid, &rec).unwrap();
            self.remote.append_log(&rid, &frame, None).unwrap();
            assert_eq!(self.v.sync_now().unwrap().applied_records, 1);
            seq
        }
    }

    fn info(hash: u8) -> FileInfo {
        FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size: 10,
            content_hash: vec![hash; 32],
            file_key: vec![199; 32],
            chunk_size: fmt::blob::MIN_CHUNK_SIZE,
            chunk_ids: vec![33; 32],
            thumb: None,
            media: None,
            chunk_lengths: Vec::new(),
        }
    }

    fn put(id: Id, parent: Id, name: &str, file: Option<FileInfo>, base_seq: u64) -> Op {
        Op::put(PutNode {
            id: id.to_vec(),
            parent_id: parent.to_vec(),
            name: name.into(),
            kind: if file.is_some() { 2 } else { 1 },
            mtime_ms: -7,
            base_seq,
            file,
        })
    }

    fn candidate(path: &str, kind: NodeKind) -> UploadCandidate {
        UploadCandidate {
            relative_path: path.into(),
            kind,
            size: 10,
            mtime_ms: -7,
            content_hash: None,
        }
    }

    #[test]
    fn locked_precedes_argument_validation() {
        let f = Fixture::new();
        let v = &f.v;
        v.lock().unwrap();
        assert_eq!(v.node_source(ROOT).unwrap_err(), SsyncError::Locked);
        assert_eq!(v.lookup_exact_children("bad", ""), Err(SsyncError::Locked));
        assert_eq!(v.resolve_dir_path(""), Err(SsyncError::Locked));
        assert_eq!(
            v.check_upload_conflicts("bad", &[]),
            Err(SsyncError::Locked)
        );
        assert_eq!(v.is_descendant("bad", "bad"), Err(SsyncError::Locked));
    }

    #[test]
    fn conflicts_use_normalized_paths_and_compare_only_files() {
        use ConflictKind::{KindMismatch, SameName};
        use NodeKind::{Dir, File};
        let f = Fixture::new();
        let v = &f.v;
        let path = format!("{NFD}/photo");
        let file = candidate(&path, File);
        let candidates = [
            candidate("clean", File),
            file.clone(),
            candidate(NFD, File),
            candidate(&path, Dir),
            candidate(&format!("{path}/child"), File),
            candidate(NFD, Dir),
            UploadCandidate {
                size: 9,
                ..file.clone()
            },
            UploadCandidate {
                mtime_ms: 0,
                ..file.clone()
            },
            UploadCandidate {
                size: 9,
                mtime_ms: 0,
                content_hash: Some([7; 32]),
                ..file.clone()
            },
            UploadCandidate {
                content_hash: Some([8; 32]),
                ..file
            },
        ];
        assert!(
            v.check_upload_conflicts(ROOT, &candidates)
                .unwrap()
                .is_empty()
        );
        let seq = f.apply(vec![
            put(DIR, ROOT_ID, NAME, None, 0),
            put(FILE, DIR, "photo", Some(info(7)), 0),
        ]);
        let hits = v.check_upload_conflicts(ROOT, &candidates).unwrap();
        let expected = [
            (1, SameName, FILE, true),
            (2, KindMismatch, DIR, false),
            (3, KindMismatch, FILE, false),
            (4, KindMismatch, FILE, false),
            (5, SameName, DIR, false),
            (6, SameName, FILE, false),
            (7, SameName, FILE, false),
            (8, SameName, FILE, true),
            (9, SameName, FILE, false),
        ];
        assert_eq!(hits.len(), expected.len());
        for (hit, (i, kind, id, identical)) in hits.iter().zip(expected) {
            assert_eq!(
                (hit.index, hit.conflict_kind, hit.likely_identical),
                (i, kind, identical)
            );
            assert_eq!(hit.existing_node, v.get_node(hex::encode(id)).unwrap());
            assert_eq!(
                hit.relative_path,
                candidates[i].relative_path.replace(NFD, NAME)
            );
        }
        f.apply(vec![Op::remove(FILE, seq)]);
        assert!(
            v.check_upload_conflicts(&hex::encode(DIR), &[candidate("photo", File)])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn duplicate_siblings_are_ordered_by_creation_then_id() {
        let f = Fixture::new();
        let v = &f.v;
        let later = [3; 16];
        let nested = [4; 16];
        f.apply(vec![put(FILE, ROOT_ID, NAME, Some(info(7)), 0)]);
        f.apply(vec![
            put(later, ROOT_ID, NAME, None, 0),
            put(DIR, ROOT_ID, NAME, None, 0),
            put(nested, later, "sub", None, 0),
        ]);
        let nodes = v.lookup_exact_children(ROOT, NFD).unwrap();
        assert_eq!(
            nodes.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            [later, DIR, FILE].map(hex::encode)
        );
        assert!(
            v.lookup_exact_children(ROOT, &nodes[0].display_name)
                .unwrap()
                .is_empty()
        );
        assert_eq!(v.resolve_dir_path("/").unwrap().as_deref(), Some(ROOT));
        assert_eq!(
            v.resolve_dir_path(&format!("/{NFD}/sub/")).unwrap(),
            Some(hex::encode(nested))
        );
        assert_eq!(
            v.resolve_dir_path(&format!("/{NAME}/absent")).unwrap(),
            None
        );
        let hits = v
            .check_upload_conflicts(ROOT, &[candidate(NFD, NodeKind::Dir)])
            .unwrap();
        assert_eq!(hits[0].existing_node, nodes[0]);
        assert!(
            v.is_descendant(&hex::encode(later), &hex::encode(nested))
                .unwrap()
        );
        assert!(
            v.is_descendant(&hex::encode(later), &hex::encode(later))
                .unwrap()
        );
        assert!(
            !v.is_descendant(&hex::encode(DIR), &hex::encode(nested))
                .unwrap()
        );
        assert!(
            !v.is_descendant(&hex::encode(nested), &hex::encode(later))
                .unwrap()
        );
        assert!(v.is_descendant(ROOT, ROOT).unwrap());
        assert!(v.is_descendant(ROOT, &hex::encode(nested)).unwrap());
        assert_eq!(
            v.is_descendant(ROOT, &hex::encode([9; 16])),
            Err(SsyncError::NotFound)
        );
    }

    #[test]
    fn invalid_paths_and_parents_are_not_missing_paths() {
        let f = Fixture::new();
        let v = &f.v;
        f.apply(vec![put(FILE, ROOT_ID, "file", Some(info(7)), 0)]);
        for path in [
            "",
            "/a",
            "a/",
            "a//b",
            "missing/.",
            "file/..",
            "b\0c",
            &"a".repeat(256),
        ] {
            assert!(
                matches!(
                    v.check_upload_conflicts(ROOT, &[candidate(path, NodeKind::File)]),
                    Err(SsyncError::InvalidArgument(_))
                ),
                "{path:?}"
            );
        }
        for path in [
            "",
            "relative",
            "//",
            "//a",
            "/a//b",
            "/a//",
            "/missing/..",
            "/./b",
        ] {
            assert!(
                matches!(
                    v.resolve_dir_path(path),
                    Err(SsyncError::InvalidArgument(_))
                ),
                "{path:?}"
            );
        }
        for path in ["/file", "/file/sub"] {
            assert_eq!(
                v.resolve_dir_path(path),
                Err(SsyncError::InvalidArgument("path segment is a file".into()))
            );
        }
        assert!(matches!(
            v.lookup_exact_children(ROOT, "bad/name"),
            Err(SsyncError::InvalidArgument(_))
        ));
        for result in [
            v.lookup_exact_children(&hex::encode(FILE), "x")
                .unwrap_err(),
            v.check_upload_conflicts(&hex::encode(FILE), &[])
                .unwrap_err(),
            v.is_descendant("bad", ROOT).unwrap_err(),
            v.is_descendant(ROOT, "bad").unwrap_err(),
            v.node_source("bad").unwrap_err(),
        ] {
            assert!(matches!(result, SsyncError::InvalidArgument(_)));
        }
        assert_eq!(
            v.lookup_exact_children(&hex::encode(DIR), "x"),
            Err(SsyncError::NotFound)
        );
        assert_eq!(
            v.check_upload_conflicts(&hex::encode(DIR), &[]),
            Err(SsyncError::NotFound)
        );
    }

    #[test]
    fn source_tracks_current_base_and_authenticates_the_referenced_op() {
        let f = Fixture::new();
        let v = &f.v;
        let seq = f.apply(vec![
            put(DIR, ROOT_ID, "dir", None, 0),
            put(FILE, DIR, "old", Some(info(7)), 0),
        ]);
        let dir = v.node_source(&hex::encode(DIR)).unwrap();
        assert_eq!(
            (
                dir.id,
                dir.parent_id,
                dir.name.as_str(),
                dir.kind,
                dir.mtime_ms,
                dir.seq,
                dir.file
            ),
            (DIR, ROOT_ID, "dir", NodeKind::Dir, -7, seq, None)
        );
        let first = v.node_source(&hex::encode(FILE)).unwrap();
        assert!(format!("{first:?}").contains("[REDACTED]"));
        assert_eq!(first.file, Some(info(7)));
        assert_eq!(first.seq, seq);
        // Stale overwrite: the conflict copy has a new seq but an older (src, op).
        let next = f.apply(vec![put(FILE, ROOT_ID, "new", Some(info(8)), 0)]);
        let copy = v
            .node_source(&hex::encode(fmt::index::conflict_id(&FILE, seq)))
            .unwrap();
        assert_eq!((copy.seq, copy.file), (next, Some(info(7))));
        let updated = v.node_source(&hex::encode(FILE)).unwrap();
        assert_eq!(
            (
                updated.id,
                updated.parent_id,
                updated.name.as_str(),
                updated.kind,
                updated.seq,
                updated.file
            ),
            (FILE, ROOT_ID, "new", NodeKind::File, next, Some(info(8)))
        );
        f.apply(vec![Op::remove(FILE, updated.seq)]);
        assert_eq!(
            v.node_source(&hex::encode(FILE)).unwrap_err(),
            SsyncError::NotFound
        );
        assert_eq!(
            v.node_source(ROOT).unwrap_err(),
            SsyncError::InvalidArgument("cannot mutate root folder".into())
        );
    }
}
