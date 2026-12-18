use super::{boolean, take};
use crate::error::invalid;
use anyhow::Result;
use data_encoding::BASE64;
use serde_json::{Value, json};
use ssync_core::{LocalState, Node, NodeKind, PinInfo, PinState, ROOT_ID, SortKey, Vault};
use zeroize::Zeroizing;

pub(super) fn number(p: &Value, k: &str, default: Option<u64>) -> Result<u64> {
    match p.get(k) {
        Some(v) => v.as_u64(),
        None => default,
    }
    .ok_or_else(invalid)
}
pub(super) fn u32_param(p: &Value, k: &str, default: u32) -> Result<u32> {
    number(p, k, Some(default.into()))?
        .try_into()
        .map_err(|_| invalid())
}
pub(super) fn page(p: &Value) -> Result<(u32, u32)> {
    Ok((u32_param(p, "offset", 0)?, u32_param(p, "limit", 200)?))
}
pub(super) fn node(n: Node) -> Value {
    json!({"id":n.id,"parent_id":n.parent_id,"name":n.name,"display_name":n.display_name,
        "kind":match n.kind {NodeKind::Dir=>"dir",NodeKind::File=>"file"},"size":n.size,
        "mtime_ms":n.mtime_ms,"mime":n.mime,"width":n.width,"height":n.height,
        "duration_ms":n.duration_ms,"taken_at_ms":n.taken_at_ms,"has_thumb":n.has_thumb,
        "pin":match n.pin {PinState::None=>"none",PinState::Pinned=>"pinned",PinState::Inherited=>"inherited"},
        "local":match n.local {LocalState::None=>"none",LocalState::Partial=>"partial",LocalState::Full=>"full"}})
}
fn nodes(items: Vec<Node>) -> Value {
    Value::Array(items.into_iter().map(node).collect())
}
fn pin(p: PinInfo) -> Value {
    json!({"node":node(p.node),"file_count":p.file_count,"total_bytes":p.total_bytes,
        "local_file_count":p.local_file_count,"local_bytes":p.local_bytes})
}
pub(super) fn children(v: &Vault, p: &mut Value) -> Result<Value> {
    let parent = match p.get("parent_id") {
        None => ROOT_ID.into(),
        _ => {
            let id = take(p, "parent_id")?;
            if id.is_empty() { ROOT_ID.into() } else { id }
        }
    };
    let sort = match p
        .get("sort")
        .map(|s| s.as_str().ok_or_else(invalid))
        .transpose()?
        .unwrap_or("name")
    {
        "name" => SortKey::Name,
        "mtime" => SortKey::Mtime,
        "size" => SortKey::Size,
        "taken_at" => SortKey::TakenAt,
        _ => return Err(invalid()),
    };
    let (offset, limit) = page(p)?;
    let items = v.list_children(
        parent.clone(),
        sort,
        boolean(p, "descending", false)?,
        offset,
        limit.clamp(1, 1000),
    )?;
    Ok(json!({"items":nodes(items),"total":v.child_count(parent)?}))
}
pub(super) fn ancestors(v: &Vault, p: &mut Value) -> Result<Value> {
    Ok(json!({"items":nodes(v.ancestors(take(p,"id")?)?)}))
}
pub(super) fn search(v: &Vault, p: &mut Value) -> Result<Value> {
    let (offset, limit) = page(p)?;
    Ok(json!({"items":nodes(v.search(take(p,"query")?,offset,limit.clamp(1,500))?)}))
}
pub(super) fn range(v: &Vault, p: &mut Value) -> Result<Value> {
    let id = take(p, "id")?;
    super::explorer::id(&id)?;
    let offset = number(p, "offset", Some(0))?;
    let len = u32_param(p, "length", 1 << 20)?.min(4 << 20);
    let n = v.get_node(id.clone())?;
    if len == 0 || n.kind != NodeKind::File {
        return Err(invalid());
    }
    let bytes = Zeroizing::new(if offset >= n.size {
        Vec::new()
    } else {
        v.read_file(id, offset, u64::from(len).min(n.size - offset) as u32)?
    });
    let eof = bytes.is_empty() || offset.saturating_add(bytes.len() as u64) >= n.size;
    let mut reply = json!({"offset":offset,"size":n.size,"mime":n.mime,"eof":eof});
    reply["data_b64"] = Value::String(BASE64.encode(&bytes));
    Ok(reply)
}
pub(super) fn preview(v: &Vault, p: &mut Value) -> Result<Value> {
    const MAX: u32 = 8 << 20;
    let max = u32_param(p, "max_bytes", MAX)?.clamp(1, MAX) as usize;
    let id = take(p, "id")?;
    let n = v.get_node(id.clone())?;
    if n.kind != NodeKind::File {
        return Err(invalid());
    }
    let reader = v.open_file(id)?;
    let size = reader.size()?;
    let mut buf = Zeroizing::new(Vec::with_capacity(size.min(max as u64) as usize));
    loop {
        let chunk = Zeroizing::new(reader.read_next((max - buf.len()).min(1 << 20) as u32)?);
        buf.extend_from_slice(&chunk);
        if chunk.is_empty() || buf.len() == max || buf.len() as u64 == size {
            break;
        }
    }
    let mut reply = json!({"size":size,"mime":n.mime,"truncated":size > buf.len() as u64});
    reply["data_b64"] = Value::String(BASE64.encode(&buf));
    Ok(reply)
}
pub(super) fn pins(v: &Vault, p: &Value) -> Result<Value> {
    let (offset, limit) = page(p)?;
    if limit > 1000 {
        return Err(invalid());
    }
    let items: Vec<_> = v.list_pins(offset, limit)?.into_iter().map(pin).collect();
    Ok(json!({"items":items,"total":v.pin_count()?}))
}
