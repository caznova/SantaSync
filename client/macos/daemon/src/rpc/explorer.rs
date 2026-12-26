//! Explorer mutations operate on authoritative sources, never on display names or cached file data.
use super::{Daemon, browse};
use crate::{
    commit::{self, Lane},
    error::invalid,
    state::Credentials,
};
use anyhow::Result;
use serde_json::{Value, json};
use ssync_core::{NodeKind, ROOT_ID};
use ssync_format::{Id, Op, PutNode, random_id};
use std::{
    collections::HashSet,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) fn optional<'a>(p: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(v.as_str().ok_or_else(invalid)?)),
    }
}
pub(super) fn nonempty<'a>(p: &'a Value, key: &str) -> Result<Option<&'a str>> {
    Ok(optional(p, key)?.filter(|s| !s.is_empty()))
}
pub(super) fn required<'a>(p: &'a Value, key: &str) -> Result<&'a str> {
    nonempty(p, key)?.ok_or_else(invalid)
}
pub(super) fn strings<'a>(p: &'a Value, key: &str) -> Result<Vec<&'a str>> {
    p[key]
        .as_array()
        .filter(|v| !v.is_empty())
        .ok_or_else(invalid)?
        .iter()
        .map(|v| v.as_str().filter(|s| !s.is_empty()).ok_or_else(invalid))
        .collect()
}
pub(super) fn normalize(s: &str) -> Result<String> {
    ssync_format::normalize_name(s).map_err(|_| invalid())
}
pub(super) fn id(s: &str) -> Result<Id> {
    let mut id = [0; 16];
    hex::decode_to_slice(s, &mut id).map_err(|_| invalid())?;
    Ok(id)
}
pub(super) struct Mutation<'a> {
    d: &'a Daemon,
    pub c: Credentials,
    lane: Lane,
    pub head: u64,
}
impl<'a> Mutation<'a> {
    pub fn new(d: &'a Daemon) -> Result<Self> {
        d.unlocked()?;
        let c = d.state.credentials()?;
        commit::authenticate(&c)?;
        let sync = d.state.sync_now()?;
        d.events.synced(&sync);
        Ok(Self {
            d,
            c,
            lane: Lane::new()?,
            head: sync.head_seq,
        })
    }
    fn publish(&mut self, ops: Vec<Op>, check: impl Fn() -> Result<()>) -> Result<()> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
        let frame = self.lane.frame(&self.c, now, ops)?;
        check()?;
        self.head = frame.publish_at(&self.c, &self.d.state, &self.d.events, Some(self.head))?;
        Ok(())
    }
    pub fn put(
        &mut self,
        node: PutNode,
        check: impl Fn() -> Result<()>,
    ) -> Result<ssync_core::Node> {
        let id = hex::encode(&node.id);
        self.publish(vec![Op::put(node)], check)?;
        Ok(self.d.state.vault.get_node(id)?)
    }
}
impl Daemon {
    pub(super) fn directory(&self, id: &str) -> Result<()> {
        if self.state.vault.get_node(id.into())?.kind != NodeKind::Dir {
            return Err(invalid());
        }
        Ok(())
    }
    pub(super) fn create_folder(&self, p: &Value) -> Result<Value> {
        let mut tx = Mutation::new(self)?;
        let parent = nonempty(p, "parent_id")?.unwrap_or(ROOT_ID);
        let name = normalize(required(p, "name")?)?;
        if parent == ROOT_ID && name == ssync_core::TRASH_DIR_NAME {
            return Err(invalid());
        }
        // Exact lookup also requires a visible directory parent.
        if !self
            .state
            .vault
            .lookup_exact_children(parent, &name)?
            .is_empty()
        {
            return Err(invalid());
        }
        Ok(browse::node(tx.put(
            commit::put(random_id()?, id(parent)?, name, None),
            || Ok(()),
        )?))
    }
    /// Rename through Core's version-aware mutation lane: it re-seals the entry with the writer
    /// its FileInfo version needs, so v2 metadata and key slots survive unchanged.
    pub(super) fn rename_node(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let v = &self.state.vault;
        let id = required(p, "id")?;
        let name = normalize(required(p, "new_name")?)?;
        let src = v.node_source(id)?;
        if src.id == ssync_core::trash_root_id()
            || (src.parent_id == ssync_format::ROOT_ID && name == ssync_core::TRASH_DIR_NAME)
        {
            return Err(invalid());
        }
        if src.name != name
            && v.lookup_exact_children(&hex::encode(src.parent_id), &name)?
                .iter()
                .any(|n| n.id != id)
        {
            return Err(invalid());
        }
        let node = v.rename_node(id.into(), name)?;
        self.events.synced(&self.state.sync_now()?);
        Ok(browse::node(node))
    }
    pub(super) fn delete_nodes(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let ids: Vec<String> = if p.get("ids").is_none() {
            vec![required(p, "id")?.to_owned()]
        } else {
            strings(p, "ids")?.into_iter().map(str::to_owned).collect()
        };
        let trash_root = hex::encode(ssync_core::trash_root_id());
        if ids.iter().any(|id| id == &trash_root) {
            return Err(invalid());
        }
        let count = self.state.vault.delete_nodes(ids)?;
        let sync = self.state.sync_now()?;
        self.events.synced(&sync);
        self.events.update_unlocked(json!({
            "pin_count": self.state.vault.pin_count()?,
            "trash_count": self.state.vault.trash_count()?,
            "storage": super::cached_storage(&self.state)?,
        }));
        Ok(json!({"deleted_count": count, "head_seq": sync.head_seq}))
    }
    pub(super) fn move_nodes(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let target = required(p, "target_parent_id")?;
        self.directory(target)?;
        let parent = id(target)?;
        let v = &self.state.vault;
        let mut seen = HashSet::new();
        let mut names = HashSet::new();
        let mut moving: Vec<String> = Vec::new();
        for id in strings(p, "ids")?.into_iter().filter(|id| seen.insert(*id)) {
            let src = v.node_source(id)?;
            if src.id == ssync_core::trash_root_id()
                || (parent == ssync_format::ROOT_ID && src.name == ssync_core::TRASH_DIR_NAME)
                || v.is_descendant(id, target)?
            {
                return Err(invalid());
            }
            if src.parent_id == parent {
                continue;
            }
            if !names.insert(src.name.clone())
                || !v.lookup_exact_children(target, &src.name)?.is_empty()
            {
                return Err(invalid());
            }
            moving.push(id.to_owned());
        }
        let count = moving.len();
        if count > 0 {
            v.move_nodes(moving, target.into())?;
            self.events.synced(&self.state.sync_now()?);
        }
        Ok(json!({"moved_count":count,"head_seq":self.state.credentials()?.head}))
    }
}
