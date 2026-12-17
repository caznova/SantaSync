//! Explorer mutations operate on authoritative sources, never on display names or cached file data.
use super::{Daemon, browse, storage};
use crate::{
    commit::{self, Lane},
    error::invalid,
    state::Credentials,
};
use anyhow::Result;
use serde_json::{Value, json};
use ssync_core::{NodeKind, ROOT_ID};
use ssync_format::{Id, Op, PutNode, random_id, record::MAX_OPS_PER_RECORD};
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
    fn batch(&mut self, ops: Vec<Op>) -> Result<()> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
        let mut frames = Vec::new();
        let mut ops = ops.into_iter().peekable();
        while ops.peek().is_some() {
            frames.push(self.lane.frame(
                &self.c,
                now,
                ops.by_ref().take(MAX_OPS_PER_RECORD).collect(),
            )?);
        }
        for frame in frames {
            self.head =
                frame.publish_at(&self.c, &self.d.state, &self.d.events, Some(self.head))?;
        }
        Ok(())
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
        let mut tx = Mutation::new(self)?;
        let ids = if p.get("ids").is_none() {
            vec![required(p, "id")?]
        } else {
            strings(p, "ids")?
        };
        let mut seen = HashSet::new();
        let mut ops = Vec::new();
        for id in ids.into_iter().filter(|id| seen.insert(*id)) {
            let src = self.state.vault.node_source(id)?;
            ops.push(Op::remove(src.id, src.seq));
        }
        let count = ops.len();
        tx.batch(ops)?;
        self.events.update_unlocked(
            json!({"pin_count":self.state.vault.pin_count()?,"storage":storage(&self.state)?}),
        );
        Ok(json!({"deleted_count":count,"head_seq":tx.head}))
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
            if v.is_descendant(id, target)? {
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
