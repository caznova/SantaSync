use super::{Daemon, browse, explorer, take};
use anyhow::Result;
use data_encoding::BASE64;
use serde_json::{Value, json};
use ssync_core::{DeletedNode, NodeKind, NodeLifecycle, NodeVersion, TrashItem, Vault};
use zeroize::Zeroizing;

fn kind_str(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Dir => "dir",
        NodeKind::File => "file",
    }
}

fn lifecycle_str(lifecycle: NodeLifecycle) -> &'static str {
    match lifecycle {
        NodeLifecycle::Live => "live",
        NodeLifecycle::Trashed => "trashed",
        NodeLifecycle::Purged => "purged",
    }
}

fn trash_item_json(item: TrashItem) -> Value {
    json!({
        "node": browse::node(item.node),
        "original_parent_id": item.original_parent_id,
        "original_parent_path": item.original_parent_path,
        "trashed_seq": item.trashed_seq,
        "trashed_at_ms": item.trashed_at_ms,
    })
}

fn node_version_json(v: NodeVersion) -> Value {
    json!({
        "node_id": v.node_id,
        "version_seq": v.version_seq,
        "source_seq": v.source_seq,
        "source_op": v.source_op,
        "name": v.name,
        "parent_id": v.parent_id,
        "parent_path": v.parent_path,
        "kind": kind_str(v.kind),
        "size": v.size,
        "mtime_ms": v.mtime_ms,
        "created_at_ms": v.created_at_ms,
        "device_name": v.device_name,
        "content_hash_hex": v.content_hash_hex,
        "has_thumb": v.has_thumb,
        "is_current_head": v.is_current_head,
        "lifecycle": lifecycle_str(v.lifecycle),
    })
}

fn deleted_node_json(d: DeletedNode) -> Value {
    json!({
        "id": d.id,
        "name": d.name,
        "kind": kind_str(d.kind),
        "size": d.size,
        "mtime_ms": d.mtime_ms,
        "deleted_seq": d.deleted_seq,
        "deleted_at_ms": d.deleted_at_ms,
        "device_name": d.device_name,
        "original_parent_id": d.original_parent_id,
        "original_parent_path": d.original_parent_path,
        "version_count": d.version_count,
    })
}

pub(super) fn list_trash(v: &Vault, p: &Value) -> Result<Value> {
    let (offset, limit) = browse::page(p)?;
    let items: Vec<Value> = v
        .list_trash(offset, limit.clamp(1, 1000))?
        .into_iter()
        .map(trash_item_json)
        .collect();
    Ok(json!({
        "items": items,
        "total": v.trash_count()?,
    }))
}

pub(super) fn list_node_versions(v: &Vault, p: &mut Value) -> Result<Value> {
    let id = take(p, "id")?;
    let max_versions = v.version_history_limit()?;
    let items: Vec<Value> = v
        .list_node_versions(id)?
        .into_iter()
        .map(node_version_json)
        .collect();
    Ok(json!({
        "items": items,
        "max_versions": max_versions,
    }))
}

pub(super) fn list_deleted_nodes(v: &Vault, p: &Value) -> Result<Value> {
    let (offset, limit) = browse::page(p)?;
    let capped = limit.clamp(1, 500);
    let parent_id = explorer::nonempty(p, "parent_id")?.map(str::to_owned);
    let query = explorer::nonempty(p, "query")?.map(str::to_owned);
    let has_query = query.as_ref().is_some_and(|q| !q.trim().is_empty());
    if has_query {
        const COUNT_PAGE: u32 = 1000;
        let mut raw = v.list_deleted_nodes(
            parent_id.clone(),
            query.clone(),
            offset,
            capped.saturating_add(1),
        )?;
        let has_more = raw.len() > capped as usize;
        if has_more {
            raw.truncate(capped as usize);
        }
        let total = if has_more {
            let mut count = u64::from(offset).saturating_add(capped as u64);
            let mut scan = offset.saturating_add(capped);
            loop {
                let batch =
                    v.list_deleted_nodes(parent_id.clone(), query.clone(), scan, COUNT_PAGE)?;
                count = count.saturating_add(batch.len() as u64);
                if batch.len() < COUNT_PAGE as usize {
                    break;
                }
                scan = scan.saturating_add(COUNT_PAGE);
            }
            count
        } else if offset > 0 && raw.is_empty() {
            let mut count = 0u64;
            let mut scan = 0u32;
            loop {
                let batch =
                    v.list_deleted_nodes(parent_id.clone(), query.clone(), scan, COUNT_PAGE)?;
                count = count.saturating_add(batch.len() as u64);
                if batch.len() < COUNT_PAGE as usize {
                    break;
                }
                scan = scan.saturating_add(COUNT_PAGE);
            }
            count
        } else {
            u64::from(offset).saturating_add(raw.len() as u64)
        };
        let items: Vec<Value> = raw.into_iter().map(deleted_node_json).collect();
        Ok(json!({
            "items": items,
            "total": total,
        }))
    } else {
        let total = v.deleted_node_count(parent_id.clone())?;
        let items: Vec<Value> = v
            .list_deleted_nodes(parent_id, None, offset, capped)?
            .into_iter()
            .map(deleted_node_json)
            .collect();
        Ok(json!({
            "items": items,
            "total": total,
        }))
    }
}

pub(super) fn read_node_version_preview(v: &Vault, p: &mut Value) -> Result<Value> {
    const MAX: u32 = 8 << 20;
    let max = browse::u32_param(p, "max_bytes", MAX)?.clamp(1, MAX) as usize;
    let id = take(p, "id")?;
    let version_seq = browse::number(p, "version_seq", None)?;
    let reader = v.open_node_version(id, version_seq)?;
    let size = reader.size()?;
    let mime = reader.mime()?;
    let mut buf = Zeroizing::new(Vec::with_capacity(size.min(max as u64) as usize));
    loop {
        let chunk = Zeroizing::new(reader.read_next((max - buf.len()).min(1 << 20) as u32)?);
        buf.extend_from_slice(&chunk);
        if chunk.is_empty() || buf.len() == max || buf.len() as u64 == size {
            break;
        }
    }
    let mut reply = json!({
        "size": size,
        "mime": mime,
        "truncated": size > buf.len() as u64,
    });
    reply["data_b64"] = Value::String(BASE64.encode(&buf));
    Ok(reply)
}

impl Daemon {
    fn sync_and_refresh_counts(&self) -> Result<u64> {
        let sync = self.state.sync_now()?;
        self.events.synced(&sync);
        let v = &self.state.vault;
        self.events.update_unlocked(json!({
            "pin_count": v.pin_count()?,
            "trash_count": v.trash_count()?,
            "storage": super::cached_storage(&self.state)?,
        }));
        Ok(sync.head_seq)
    }

    pub(super) fn version_history_limit(&self) -> Result<Value> {
        self.unlocked()?;
        let max_versions = self.state.vault.version_history_limit()?;
        Ok(json!({ "max_versions": max_versions }))
    }

    pub(super) fn set_version_history_limit(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let max_versions = browse::u32_param(p, "max_versions", 0)?;
        self.state.vault.set_version_history_limit(max_versions)?;
        Ok(json!({ "max_versions": self.state.vault.version_history_limit()? }))
    }

    pub(super) fn trash_nodes(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let ids: Vec<String> = explorer::strings(p, "ids")?
            .into_iter()
            .map(str::to_owned)
            .collect();
        let count = self.state.vault.trash_nodes(ids)?;
        let head = self.sync_and_refresh_counts()?;
        Ok(json!({
            "trashed_count": count,
            "head_seq": head,
        }))
    }

    pub(super) fn restore_trash_nodes(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let ids: Vec<String> = explorer::strings(p, "ids")?
            .into_iter()
            .map(str::to_owned)
            .collect();
        let nodes = self.state.vault.restore_trash_nodes(ids)?;
        let head = self.sync_and_refresh_counts()?;
        let items: Vec<Value> = nodes.into_iter().map(browse::node).collect();
        Ok(json!({
            "items": items,
            "head_seq": head,
        }))
    }

    pub(super) fn purge_trash_nodes(&self, p: &Value) -> Result<Value> {
        self.unlocked()?;
        let ids: Vec<String> = explorer::strings(p, "ids")?
            .into_iter()
            .map(str::to_owned)
            .collect();
        let count = self.state.vault.purge_trash_nodes(ids)?;
        let head = self.sync_and_refresh_counts()?;
        Ok(json!({
            "purged_count": count,
            "head_seq": head,
        }))
    }

    pub(super) fn empty_trash(&self) -> Result<Value> {
        self.unlocked()?;
        let count = self.state.vault.empty_trash()?;
        let head = self.sync_and_refresh_counts()?;
        Ok(json!({
            "emptied_count": count,
            "head_seq": head,
        }))
    }

    pub(super) fn restore_node_version(&self, p: &mut Value) -> Result<Value> {
        self.unlocked()?;
        let id = take(p, "id")?;
        let version_seq = browse::number(p, "version_seq", None)?;
        let node = self.state.vault.restore_node_version(id, version_seq)?;
        self.sync_and_refresh_counts()?;
        Ok(browse::node(node))
    }
}
