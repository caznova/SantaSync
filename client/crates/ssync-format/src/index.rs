//! The index reducer (FORMAT.md §5.2) over a point-lookup storage trait.
//!
//! The reducer only calls [`NodeStore::get`] and [`NodeStore::put`]. Per op it performs a constant
//! number of lookups plus one ancestor walk. Creates in the same record share verified paths
//! to the root, so a run of creates reads each distinct ancestor at most once in a valid tree. The root folder (all-zero id) is implicit: it is never stored and never written.

use std::collections::{HashMap, HashSet};

use crate::{
    Id,
    blob::chunk_count_for_version,
    name::{conflict_name, display_name, is_valid_name},
    record::{FileInfo, LogRecord, NodeKind, Op, PutNode, op},
};

/// The root folder id.
pub const ROOT_ID: Id = [0; 16];

/// The first candidate plus at most 16 re-derivations (FORMAT §5.2).
const MAX_CONFLICT_ID_ATTEMPTS: usize = 17;

/// State of one node: the `PutNode` fields (except `base_seq`), `seq`, `created_seq`, `removed`.
#[derive(Clone, PartialEq)]
pub struct Node {
    pub id: Id,
    pub parent_id: Id,
    pub name: String,
    /// Always `Dir` or `File`.
    pub kind: NodeKind,
    pub mtime_ms: i64,
    /// `Some` exactly when `kind == File`. Holds the file key.
    pub file: Option<FileInfo>,
    /// Seq of the record that last wrote this node.
    pub seq: u64,
    /// Seq of the record that created this node.
    pub created_seq: u64,
    pub removed: bool,
}

impl std::fmt::Debug for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Node")
            .field("id", &hex::encode(self.id))
            .field("parent_id", &hex::encode(self.parent_id))
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("mtime_ms", &self.mtime_ms)
            .field("file", &self.file)
            .field("seq", &self.seq)
            .field("created_seq", &self.created_seq)
            .field("removed", &self.removed)
            .finish()
    }
}

impl Node {
    pub fn content_hash(&self) -> Option<&[u8]> {
        self.file.as_ref().map(|f| f.content_hash.as_slice())
    }
}

/// Point-lookup storage the reducer runs on. ssync-core implements it on SQLite; [`MemoryStore`]
/// is the reference implementation. The root id is never passed to `put` and `get(ROOT_ID)` is
/// never called by the reducer.
pub trait NodeStore {
    type Error;
    fn get(&self, id: &Id) -> Result<Option<Node>, Self::Error>;
    /// Insert or replace the node with `node.id`.
    fn put(&mut self, node: Node) -> Result<(), Self::Error>;
}

/// Errors that stop the reducer. Invalid ops never cause one; they are reported and skipped.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError<E> {
    #[error("node store: {0}")]
    Store(E),
    /// The stored tree already contains a parent cycle. The reducer never creates one, so the
    /// store was modified behind its back.
    #[error("index corrupt: parent cycle through {}", hex::encode(.0))]
    CorruptCycle(Id),
}

/// Why an op was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidOp {
    EmptyOp,
    IdLength,
    ParentIdLength,
    RootId,
    Kind,
    Name,
    FilePresence,
    ContentHashLength,
    FileKeyLength,
    FormatVersion,
    KeySlots,
    ChunkKeySlots,
    ChunkSize,
    ChunkIdsLength,
    ThumbIdLength,
    KindChange,
    /// Local batch requires a remove that cannot match the node version.
    RemoveBaseSeq,
    /// Every derived conflict id was already taken (see `conflict_id`).
    ConflictIdTaken,
}

/// What one op did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpOutcome {
    Created {
        id: Id,
        reparented_to_root: bool,
    },
    Replaced {
        id: Id,
        reparented_to_root: bool,
    },
    /// Rule 2: the current version was copied to `copy_id`, then the incoming version replaced `id`.
    Conflict {
        id: Id,
        copy_id: Id,
        reparented_to_root: bool,
    },
    Removed {
        id: Id,
    },
    /// `RemoveNode` for a missing node or with a stale `base_seq`.
    RemoveIgnored {
        id: Id,
    },
    Invalid(InvalidOp),
}

impl OpOutcome {
    /// Node ids whose stored state changed.
    pub fn changed_ids(&self) -> Vec<Id> {
        match self {
            Self::Created { id, .. } | Self::Replaced { id, .. } | Self::Removed { id } => {
                vec![*id]
            }
            Self::Conflict { id, copy_id, .. } => vec![*id, *copy_id],
            Self::RemoveIgnored { .. } | Self::Invalid(_) => vec![],
        }
    }
}

fn node_id(bytes: &[u8]) -> Result<Id, InvalidOp> {
    let id = bytes.try_into().map_err(|_| InvalidOp::IdLength)?;
    if id == ROOT_ID {
        return Err(InvalidOp::RootId);
    }
    Ok(id)
}

/// Stateless validity checks of a `PutNode` (everything except the kind-change rule).
pub fn validate_put(put: &PutNode) -> Result<(Id, Id, NodeKind), InvalidOp> {
    let id = node_id(&put.id)?;
    let parent = put
        .parent_id
        .as_slice()
        .try_into()
        .map_err(|_| InvalidOp::ParentIdLength)?;
    let kind = match NodeKind::try_from(put.kind) {
        Ok(k @ (NodeKind::Dir | NodeKind::File)) => k,
        _ => return Err(InvalidOp::Kind),
    };
    if !is_valid_name(&put.name) {
        return Err(InvalidOp::Name);
    }
    match (kind, &put.file) {
        (NodeKind::Dir, None) => {}
        (NodeKind::File, Some(file)) => validate_file(file)?,
        _ => return Err(InvalidOp::FilePresence),
    }
    Ok((id, parent, kind))
}

pub(crate) fn validate_file(file: &FileInfo) -> Result<(), InvalidOp> {
    if file.content_hash.len() != 32 {
        return Err(InvalidOp::ContentHashLength);
    }
    if file.file_key.len() != 32 {
        return Err(InvalidOp::FileKeyLength);
    }
    if file.format_version > 3 {
        return Err(InvalidOp::FormatVersion);
    }
    let count = if file.format_version == 3 {
        crate::blob::check_chunk_size_for_version(file.chunk_size, 3)
            .map_err(|_| InvalidOp::ChunkSize)?;
        if (file.size == 0) != file.chunk_lengths.is_empty() {
            return Err(InvalidOp::ChunkIdsLength);
        }
        let mut sum = 0u64;
        for &len in &file.chunk_lengths {
            if !(1..=file.chunk_size).contains(&len) {
                return Err(InvalidOp::ChunkSize);
            }
            sum = sum
                .checked_add(u64::from(len))
                .ok_or(InvalidOp::ChunkSize)?;
        }
        if sum != file.size {
            return Err(InvalidOp::ChunkSize);
        }
        file.chunk_lengths.len() as u64
    } else {
        if !file.chunk_lengths.is_empty() {
            return Err(InvalidOp::ChunkSize);
        }
        chunk_count_for_version(file.size, file.chunk_size, file.format_version)
            .map_err(|_| InvalidOp::ChunkSize)?
    };
    if (!file.uses_v2_envelope() && !file.key_slots.is_empty())
        || file.key_slots.len() > FileInfo::MAX_KEY_SLOTS
        || file.key_slots.iter().any(|k| k.len() != 32)
    {
        return Err(InvalidOp::KeySlots);
    }
    if !file.chunk_key_slots.is_empty()
        && (!file.uses_v2_envelope()
            || file.chunk_key_slots.len() as u64 != count
            || file
                .chunk_key_slots
                .iter()
                .any(|&s| usize::from(s) > file.key_slots.len()))
    {
        return Err(InvalidOp::ChunkKeySlots);
    }
    if count.checked_mul(32) != Some(file.chunk_ids.len() as u64) {
        return Err(InvalidOp::ChunkIdsLength);
    }
    if file.thumb.as_ref().is_some_and(|t| t.blob_id.len() != 32) {
        return Err(InvalidOp::ThumbIdLength);
    }
    Ok(())
}

pub(crate) enum ValidatedOp<'a> {
    Put {
        put: &'a PutNode,
        id: Id,
        parent: Id,
        kind: NodeKind,
    },
    Remove {
        id: Id,
        base_seq: u64,
    },
}

fn check_kind(existing: Option<NodeKind>, kind: NodeKind) -> Result<(), InvalidOp> {
    if existing.is_some_and(|old| old != kind) {
        Err(InvalidOp::KindChange)
    } else {
        Ok(())
    }
}

mod admission;
pub(crate) use admission::RecordFacts;

/// A content-changing file put needs a copy unless it replaces this exact version.
fn replacement_base(kind: NodeKind, old_hash: Option<&[u8]>, put: &PutNode) -> Option<u64> {
    (kind == NodeKind::File && old_hash != put.content_hash()).then_some(put.base_seq)
}

fn needs_copy(kind: NodeKind, old_hash: Option<&[u8]>, old_seq: u64, put: &PutNode) -> bool {
    replacement_base(kind, old_hash, put).is_some_and(|base| base != old_seq)
}

/// All checks that need only the op, never the current index or writer policy.
pub(crate) fn validate_op(op: &Op) -> Result<ValidatedOp<'_>, InvalidOp> {
    match op.kind.as_ref().ok_or(InvalidOp::EmptyOp)? {
        op::Kind::Put(put) => {
            let (id, parent, kind) = validate_put(put)?;
            Ok(ValidatedOp::Put {
                put,
                id,
                parent,
                kind,
            })
        }
        op::Kind::Remove(rm) => Ok(ValidatedOp::Remove {
            id: node_id(&rm.id)?,
            base_seq: rm.base_seq,
        }),
    }
}

/// `first 16 bytes of blake3("sSync v1 conflict" ‖ id ‖ u64_be(seq))`.
pub fn conflict_id(id: &Id, seq: u64) -> Id {
    let mut h = blake3::Hasher::new();
    h.update(b"sSync v1 conflict");
    h.update(id);
    h.update(&seq.to_be_bytes());
    let mut out = [0; 16];
    out.copy_from_slice(&h.finalize().as_bytes()[..16]);
    out
}

/// Applies every op of an authenticated, decoded record with sequence number `seq`.
/// A record with an invalid device id or too many ops is skipped (no op outcomes).
/// On the wire path `open_record` already reports these failures as `Error::Decode`.
pub fn apply_record<S: NodeStore>(
    store: &mut S,
    seq: u64,
    record: &LogRecord,
) -> Result<Vec<OpOutcome>, ApplyError<S::Error>> {
    if record.check_shape().is_err() {
        return Ok(Vec::new());
    }
    let mut rooted_dirs = HashSet::new();
    record
        .ops
        .iter()
        .map(|op| apply_op_with(store, seq, op, Some(&mut rooted_dirs)))
        .collect()
}

/// Applies one op as part of the record with sequence number `seq`.
pub fn apply_op<S: NodeStore>(
    store: &mut S,
    seq: u64,
    op: &Op,
) -> Result<OpOutcome, ApplyError<S::Error>> {
    apply_op_with(store, seq, op, None)
}

fn apply_op_with<S: NodeStore>(
    store: &mut S,
    seq: u64,
    op: &Op,
    rooted_dirs: Option<&mut HashSet<Id>>,
) -> Result<OpOutcome, ApplyError<S::Error>> {
    match validate_op(op) {
        Err(why) => Ok(OpOutcome::Invalid(why)),
        Ok(ValidatedOp::Put {
            put,
            id,
            parent,
            kind,
        }) => apply_put(store, seq, put, id, parent, kind, rooted_dirs),
        Ok(ValidatedOp::Remove { id, base_seq }) => apply_remove(store, seq, id, base_seq),
    }
}

fn get<S: NodeStore>(store: &S, id: &Id) -> Result<Option<Node>, ApplyError<S::Error>> {
    store.get(id).map_err(ApplyError::Store)
}

fn put_node<S: NodeStore>(store: &mut S, node: Node) -> Result<(), ApplyError<S::Error>> {
    store.put(node).map_err(ApplyError::Store)
}

fn apply_put<S: NodeStore>(
    store: &mut S,
    seq: u64,
    put: &PutNode,
    id: Id,
    parent: Id,
    kind: NodeKind,
    mut rooted_dirs: Option<&mut HashSet<Id>>,
) -> Result<OpOutcome, ApplyError<S::Error>> {
    let existing = get(store, &id)?;
    if let Err(why) = check_kind(existing.as_ref().map(|cur| cur.kind), kind) {
        return Ok(OpOutcome::Invalid(why));
    }
    // A verified directory's path cannot contain a not-yet-created node. For
    // existing nodes that inference does not hold: always check the whole path.
    let create_cache = if existing.is_none() {
        rooted_dirs.as_deref_mut()
    } else {
        None
    };
    let (parent_id, reparented) = resolve_parent(store, &id, parent, create_cache)?;
    let incoming = |created_seq| Node {
        id,
        parent_id,
        name: put.name.clone(),
        kind,
        mtime_ms: put.mtime_ms,
        file: put.file.clone(),
        seq,
        created_seq,
        removed: false,
    };
    let Some(cur) = existing else {
        put_node(store, incoming(seq))?;
        if kind == NodeKind::Dir
            && let Some(dirs) = rooted_dirs
        {
            dirs.insert(id);
        }
        return Ok(OpOutcome::Created {
            id,
            reparented_to_root: reparented,
        });
    };
    if !needs_copy(kind, cur.content_hash(), cur.seq, put) {
        put_node(store, incoming(cur.created_seq))?;
        if kind == NodeKind::Dir
            && cur.parent_id != parent_id
            && let Some(dirs) = rooted_dirs
        {
            dirs.clear();
        }
        return Ok(OpOutcome::Replaced {
            id,
            reparented_to_root: reparented,
        });
    }
    // Rule 2: keep both versions.
    let Some(copy_id) = free_conflict_id(cur.id, cur.seq, |id| Ok(get(store, id)?.is_some()))?
    else {
        return Ok(OpOutcome::Invalid(InvalidOp::ConflictIdTaken));
    };
    let copy = Node {
        id: copy_id,
        name: conflict_name(&cur.name, cur.seq),
        seq,
        created_seq: seq,
        ..cur.clone()
    };
    put_node(store, copy)?;
    put_node(store, incoming(cur.created_seq))?;
    Ok(OpOutcome::Conflict {
        id,
        copy_id,
        reparented_to_root: reparented,
    })
}

/// Probe the first candidate and then derive from each taken id. Never overwrite a copy.
fn free_conflict_id<E>(
    id: Id,
    seq: u64,
    mut occupied: impl FnMut(&Id) -> Result<bool, E>,
) -> Result<Option<Id>, E> {
    for candidate in conflict_candidates(id, seq) {
        if !occupied(&candidate)? {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

fn conflict_candidates(id: Id, seq: u64) -> impl Iterator<Item = Id> {
    std::iter::successors(Some(id), move |id| Some(conflict_id(id, seq)))
        .skip(1)
        .take(MAX_CONFLICT_ID_ATTEMPTS)
        .filter(|id| id != &ROOT_ID)
}

/// Parent handling: the root when the parent is missing, is a file, or is the node itself or one
/// of its descendants. On creates only, reaching a verified suffix is as good as reaching root.
fn resolve_parent<S: NodeStore>(
    store: &S,
    id: &Id,
    parent: Id,
    mut create_cache: Option<&mut HashSet<Id>>,
) -> Result<(Id, bool), ApplyError<S::Error>> {
    if parent == ROOT_ID {
        return Ok((ROOT_ID, false));
    }
    let mut seen = HashSet::new();
    let mut cursor = parent;
    while cursor != ROOT_ID {
        if cursor == *id {
            return Ok((ROOT_ID, true));
        }
        if create_cache
            .as_ref()
            .is_some_and(|dirs| dirs.contains(&cursor))
        {
            break;
        }
        if !seen.insert(cursor) {
            return Err(ApplyError::CorruptCycle(cursor));
        }
        let Some(node) = get(store, &cursor)? else {
            // Only the direct parent can be missing in a store the reducer maintains.
            return Ok((ROOT_ID, true));
        };
        if node.kind != NodeKind::Dir {
            if cursor == parent {
                return Ok((ROOT_ID, true));
            }
            // Impossible in a reducer-maintained tree. Never cache a file as a directory.
            create_cache = None;
        }
        cursor = node.parent_id;
    }
    if let Some(dirs) = create_cache {
        dirs.extend(seen);
    }
    Ok((parent, false))
}

/// On read the node has one known version; before append only a range may be known.
fn remove_matches(base_seq: u64, versions: std::ops::RangeInclusive<u64>) -> bool {
    versions.contains(&base_seq)
}

fn apply_remove<S: NodeStore>(
    store: &mut S,
    seq: u64,
    id: Id,
    base_seq: u64,
) -> Result<OpOutcome, ApplyError<S::Error>> {
    match get(store, &id)? {
        Some(mut node) if remove_matches(base_seq, node.seq..=node.seq) => {
            node.removed = true;
            node.seq = seq;
            put_node(store, node)?;
            Ok(OpOutcome::Removed { id })
        }
        _ => Ok(OpOutcome::RemoveIgnored { id }),
    }
}

/// A node is visible when neither it nor any ancestor is removed. The root is always visible;
/// a missing id is not.
pub fn is_visible<S: NodeStore>(store: &S, id: &Id) -> Result<bool, ApplyError<S::Error>> {
    let mut seen = HashSet::new();
    let mut cursor = *id;
    while cursor != ROOT_ID {
        if !seen.insert(cursor) {
            return Err(ApplyError::CorruptCycle(cursor));
        }
        match get(store, &cursor)? {
            Some(node) if !node.removed => cursor = node.parent_id,
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Display names for a set of visible siblings (children of one folder), in input order.
///
/// Among siblings with the same stored name, ordered by `created_seq` and then by id,
/// the first keeps its name and later ones get ` (2)`,
/// ` (3)` … appended to the whole name.
pub fn display_names(siblings: &[Node]) -> Vec<String> {
    let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, n) in siblings.iter().enumerate() {
        groups.entry(n.name.as_str()).or_default().push(i);
    }
    let mut out = vec![String::new(); siblings.len()];
    for idxs in groups.into_values() {
        let mut idxs = idxs;
        idxs.sort_by_key(|&i| (siblings[i].created_seq, siblings[i].id));
        for (rank, i) in idxs.into_iter().enumerate() {
            out[i] = display_name(&siblings[i].name, rank);
        }
    }
    out
}

/// Display name of `node` given every visible sibling with the same name (it may include `node`).
pub fn display_name_among(node: &Node, same_name_siblings: &[Node]) -> String {
    let rank = same_name_siblings
        .iter()
        .filter(|s| {
            s.id != node.id
                && s.name == node.name
                && (s.created_seq, s.id) < (node.created_seq, node.id)
        })
        .count();
    display_name(&node.name, rank)
}

/// In-memory [`NodeStore`], the reference implementation and test double.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct MemoryStore {
    nodes: HashMap<Id, Node>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    /// Children of `parent` (visible or not). Scans; fine for tests and small trees.
    pub fn children(&self, parent: &Id) -> Vec<&Node> {
        let mut v: Vec<&Node> = self
            .nodes
            .values()
            .filter(|n| n.parent_id == *parent)
            .collect();
        v.sort_by_key(|n| n.id);
        v
    }
}

impl NodeStore for MemoryStore {
    type Error = std::convert::Infallible;

    fn get(&self, id: &Id) -> Result<Option<Node>, Self::Error> {
        Ok(self.nodes.get(id).cloned())
    }

    fn put(&mut self, node: Node) -> Result<(), Self::Error> {
        self.nodes.insert(node.id, node);
        Ok(())
    }
}

/// Result of comparing a record's `device_counter` with the highest one seen (FORMAT.md §5.3).
/// Warnings only; the record is applied regardless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterCheck {
    /// Exactly one more than the last seen (or 1 for a new device).
    Next,
    /// Skips ahead; `missing` counters were never seen.
    Gap { missing: u64 },
    /// Not above the highest seen.
    Repeat,
}

/// `last_seen`: highest counter seen for the device, `None` if never seen.
pub fn check_device_counter(last_seen: Option<u64>, counter: u64) -> CounterCheck {
    let last = last_seen.unwrap_or(0);
    if counter <= last {
        CounterCheck::Repeat
    } else if counter == last + 1 {
        CounterCheck::Next
    } else {
        CounterCheck::Gap {
            missing: counter - last - 1,
        }
    }
}
