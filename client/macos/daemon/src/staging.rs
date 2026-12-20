//! Sparse, ephemeral RAM files. Pages at rest use the format crate's authenticated chunk
//! envelope under a fresh key, unrelated to the key eventually published in the log.
use crate::{
    commit::{self, Lane, Pending},
    error::{Code, forbidden, safe},
    events::{Events, progress},
    state::State,
};
use anyhow::Result;
use ssync_format::{FileKey, Id, open_chunk, random_id, seal_chunk};
use ssync_writer::Progress;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;
const PAGE: usize = 65536;
pub const MARKER: &str = ".metadata_never_index";
pub fn metadata(s: &str) -> bool {
    s.starts_with("._")
        || matches!(
            s,
            ".DS_Store"
                | ".Spotlight-V100"
                | ".fseventsd"
                | ".Trashes"
                | ".TemporaryItems"
                | ".VolumeIcon.icns"
        )
}
pub struct Data {
    key: FileKey,
    pages: BTreeMap<usize, Vec<u8>>,
    pub len: usize,
}
impl Data {
    fn new() -> Result<Self> {
        Ok(Self {
            key: FileKey::generate()?,
            pages: BTreeMap::new(),
            len: 0,
        })
    }
    fn page(&self, i: usize) -> Result<Zeroizing<Vec<u8>>> {
        Ok(Zeroizing::new(if let Some(cipher) = self.pages.get(&i) {
            open_chunk(&self.key, 0, PAGE as u64, PAGE as u32, cipher)?
        } else {
            vec![0; PAGE]
        }))
    }
    fn write(&mut self, mut at: usize, mut input: &[u8]) -> Result<()> {
        while !input.is_empty() {
            let idx = at / PAGE;
            let off = at % PAGE;
            let n = input.len().min(PAGE - off);
            let mut page = self.page(idx)?;
            page[off..off + n].copy_from_slice(&input[..n]);
            self.pages.insert(
                idx,
                seal_chunk(&self.key, 0, PAGE as u64, PAGE as u32, &page)?,
            );
            at += n;
            input = &input[n..];
            self.len = self.len.max(at);
        }
        Ok(())
    }
    pub fn read(&self, mut at: usize, count: usize) -> Result<Zeroizing<Vec<u8>>> {
        let n = count.min(self.len.saturating_sub(at));
        let mut out = Zeroizing::new(Vec::with_capacity(n));
        while out.len() < n {
            let page = self.page(at / PAGE)?;
            let off = at % PAGE;
            let take = (n - out.len()).min(PAGE - off);
            out.extend_from_slice(&page[off..off + take]);
            at += take;
        }
        Ok(out)
    }
    fn resize(&mut self, len: usize) -> Result<()> {
        if len < self.len {
            self.pages.split_off(&len.div_ceil(PAGE));
            let off = len % PAGE;
            if off != 0 && self.pages.contains_key(&(len / PAGE)) {
                let mut p = self.page(len / PAGE)?;
                p[off..].fill(0);
                self.pages.insert(
                    len / PAGE,
                    seal_chunk(&self.key, 0, PAGE as u64, PAGE as u32, &p)?,
                );
            }
        }
        self.len = len;
        Ok(())
    }
}
pub struct Item {
    pub parent: u64,
    pub name: String,
    pub dir: bool,
    pub scratch: bool,
    pub data: Arc<Data>,
    pub dirty: Instant,
    pub pending: Option<Arc<Pending>>,
}
pub struct Overlay {
    pub items: BTreeMap<u64, Item>,
    pub nodes: HashMap<u64, Id>,
    by_node: HashMap<Id, u64>,
    next: u64,
    lane: Lane,
    flush_lane: Arc<Mutex<()>>,
    pub events: Events,
}
impl Overlay {
    pub fn new(events: Events) -> Result<Self> {
        let root = ssync_format::ROOT_ID;
        Ok(Self {
            items: BTreeMap::new(),
            nodes: HashMap::from([(1, root)]),
            by_node: HashMap::from([(root, 1)]),
            next: 3,
            lane: Lane::new()?,
            flush_lane: Default::default(),
            events,
        })
    }
    pub fn intern(&mut self, node: Id) -> u64 {
        if let Some(id) = self.by_node.get(&node) {
            return *id;
        }
        let id = self.next;
        self.next += 1;
        self.nodes.insert(id, node);
        self.by_node.insert(node, id);
        id
    }
    pub fn insert(&mut self, parent: u64, name: String, dir: bool) -> Result<u64> {
        if self.items.len() >= 4096 {
            return Err(Code("no_space").into());
        }
        let scratch = metadata(&name) || self.items.get(&parent).is_some_and(|s| s.scratch);
        let data = Data::new()?;
        let id = self.intern(random_id()?);
        self.items.insert(
            id,
            Item {
                parent,
                name,
                dir,
                scratch,
                data: Arc::new(data),
                dirty: Instant::now(),
                pending: None,
            },
        );
        self.notify();
        Ok(id)
    }
    pub fn remove(&mut self, id: u64) {
        self.items.remove(&id);
        if let Some(n) = self.nodes.remove(&id) {
            self.by_node.remove(&n);
        }
        self.notify();
    }
    pub fn discard_scratch(&mut self) {
        let mut changed = false;
        self.items.retain(|id, item| {
            if item.scratch {
                changed = true;
                if let Some(node) = self.nodes.remove(id) {
                    self.by_node.remove(&node);
                }
                false
            } else {
                true
            }
        });
        if changed {
            self.events.bump_catalog_change();
        }
    }
    pub fn notify(&self) {
        self.events.bump_catalog_change();
        self.events.update(serde_json::json!({"pending_uploads":self.items.values().filter(|s|!s.scratch).count()}))
    }
    pub fn edit(&mut self, id: u64, at: usize, input: Option<&[u8]>) -> Result<()> {
        let item = self.items.get(&id).ok_or(Code("not_found"))?;
        let len = if let Some(d) = input {
            at.checked_add(d.len())
                .ok_or(Code("no_space"))?
                .max(item.data.len)
        } else {
            at
        };
        let limit = if item.scratch { 8 << 20 } else { 256 << 20 };
        let used: usize = self
            .items
            .iter()
            .filter(|(i, s)| **i != id && s.scratch == item.scratch)
            .map(|(_, s)| s.data.len.div_ceil(PAGE) * PAGE)
            .sum();
        if len > limit || used + len.div_ceil(PAGE) * PAGE > limit {
            return Err(Code("no_space").into());
        }
        let s = self.items.get_mut(&id).unwrap();
        let data = Arc::get_mut(&mut s.data).ok_or(Code("cancelled"))?;
        if let Some(d) = input {
            data.write(at, d)?
        } else {
            data.resize(len)?
        }
        s.dirty = Instant::now();
        Ok(())
    }
    pub fn flush(
        stage: &Mutex<Self>,
        state: &State,
        cooldown: &crate::upload_cooldown::UploadCooldown,
        force: bool,
    ) -> Result<u64> {
        let lane = stage.lock().unwrap().flush_lane.clone();
        let _writer = lane.lock().unwrap();
        let epoch = stage.lock().unwrap().events.credential_epoch();
        let mut flushed = 0;
        let mut credentials = None;
        loop {
            // Pin only this immutable file during upload. Keep other NFS reads and
            // writes off the network critical path, including reads of this snapshot.
            let (id, node, parent, name, dir, data, pending, events) = {
                let o = stage.lock().unwrap();
                let Some((&id, s)) = o.items.iter().find(|(_, s)| {
                    !s.scratch
                        && !o.items.contains_key(&s.parent)
                        && (force || s.dirty.elapsed() >= Duration::from_millis(800))
                }) else {
                    break;
                };
                if o.events.read_only() {
                    if force {
                        return Err(Code::FORBIDDEN.into());
                    }
                    break;
                }
                (
                    id,
                    o.nodes[&id],
                    o.nodes[&s.parent],
                    s.name.clone(),
                    s.dir,
                    s.data.clone(),
                    s.pending.clone(),
                    o.events.clone(),
                )
            };
            // Admit only actual ready, non-scratch work, after the read-only check.
            // All callers (including lock and the background worker) share this gate.
            // Do not observe a local refusal: rounded IPC delays must not renew it.
            cooldown.check_state(state)?;
            let job = hex::encode(node);
            let size = data.len as u64;
            let mut p = Progress {
                bytes_total: size,
                files_total: u64::from(!dir),
                ..Default::default()
            };
            progress(&job, "preparing", &p);
            let result = (|| -> Result<()> {
                if credentials.is_none() {
                    let c = state.credentials()?;
                    commit::authenticate(&c)?;
                    credentials = Some(c);
                }
                let c = credentials.as_ref().unwrap();
                let intent = if let Some(p) = pending {
                    p
                } else {
                    let file = if dir {
                        None
                    } else {
                        Some(commit::upload(c, size, &job, |at, n| {
                            data.read(at as usize, n)
                        })?)
                    };
                    let mut o = stage.lock().unwrap();
                    let intent =
                        Arc::new(o.lane.prepare(c, commit::put(node, parent, name, file))?);
                    o.items.get_mut(&id).unwrap().pending = Some(intent.clone());
                    intent
                };
                p.bytes_done = size;
                progress(&job, "committing", &p);
                intent.publish(c, state, &events)
            })();
            cooldown.observe(&result);
            if let Err(e) = result {
                if forbidden(&e) && events.set_read_only(epoch) {
                    crate::events::event("error", safe(&e));
                }
                progress(&job, "failed", &p);
                return Err(e);
            }
            p.files_done = p.files_total;
            progress(&job, "done", &p);
            flushed += p.files_done;
            let mut o = stage.lock().unwrap();
            o.items.remove(&id);
            o.notify();
        }
        Ok(flushed)
    }
}
