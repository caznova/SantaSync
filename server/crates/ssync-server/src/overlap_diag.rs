use std::{
    fs::File,
    io::{BufWriter, Write},
    path::PathBuf,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Instant,
};

struct Event {
    kind: &'static str,
    put_id: u64,
    shard: u8,
    leaf: u8,
    t0: u64,
    t1: u64,
    c0: usize,
    sync: bool,
}

struct Collector {
    path: PathBuf,
    origin: Instant,
    next_put: AtomicU64,
    active_puts: AtomicUsize,
    active_syncs: AtomicUsize,
    events: Mutex<Vec<Event>>,
}

static COLLECTOR: OnceLock<Option<Collector>> = OnceLock::new();

fn collector() -> Option<&'static Collector> {
    COLLECTOR
        .get_or_init(|| {
            let path = std::env::var_os("SSYNC_OVERLAP_TRACE")?;
            if path.is_empty() {
                return None;
            }
            Some(Collector {
                path: PathBuf::from(path),
                origin: Instant::now(),
                next_put: AtomicU64::new(1),
                active_puts: AtomicUsize::new(0),
                active_syncs: AtomicUsize::new(0),
                events: Mutex::new(Vec::with_capacity(65536)),
            })
        })
        .as_ref()
}

pub(crate) fn next_put_id() -> u64 {
    collector()
        .map(|c| c.next_put.fetch_add(1, Ordering::Relaxed))
        .unwrap_or(0)
}

pub(crate) fn now_ns() -> u64 {
    collector()
        .map(|c| c.origin.elapsed().as_nanos() as u64)
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_span(
    kind: &'static str,
    put_id: u64,
    shard: u8,
    leaf: u8,
    t0: u64,
    t1: u64,
    c0: usize,
    sync: bool,
) {
    let Some(c) = collector() else {
        return;
    };
    if let Ok(mut events) = c.events.lock() {
        events.push(Event {
            kind,
            put_id,
            shard,
            leaf,
            t0,
            t1,
            c0,
            sync,
        });
    }
}

pub(crate) struct PutGuard {
    put_id: u64,
    shard: u8,
    leaf: u8,
    t0: u64,
    c0: usize,
    active: bool,
}

impl PutGuard {
    pub(crate) fn start(put_id: u64, shard: u8, leaf: u8) -> Self {
        if let Some(c) = collector() {
            let c0 = c.active_puts.fetch_add(1, Ordering::AcqRel) + 1;
            let t0 = c.origin.elapsed().as_nanos() as u64;
            Self {
                put_id,
                shard,
                leaf,
                t0,
                c0,
                active: true,
            }
        } else {
            Self {
                put_id,
                shard,
                leaf,
                t0: 0,
                c0: 0,
                active: false,
            }
        }
    }
}

impl Drop for PutGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Some(c) = collector() {
            let t1 = c.origin.elapsed().as_nanos() as u64;
            c.active_puts.fetch_sub(1, Ordering::AcqRel);
            record_span(
                "put_total",
                self.put_id,
                self.shard,
                self.leaf,
                self.t0,
                t1,
                self.c0,
                false,
            );
        }
    }
}

pub(crate) struct SyncGuard {
    kind: &'static str,
    put_id: u64,
    shard: u8,
    leaf: u8,
    t0: u64,
    c0: usize,
    active: bool,
}

impl SyncGuard {
    pub(crate) fn start(kind: &'static str, put_id: u64, shard: u8, leaf: u8) -> Self {
        if let Some(c) = collector() {
            let c0 = c.active_syncs.fetch_add(1, Ordering::AcqRel) + 1;
            let t0 = c.origin.elapsed().as_nanos() as u64;
            Self {
                kind,
                put_id,
                shard,
                leaf,
                t0,
                c0,
                active: true,
            }
        } else {
            Self {
                kind,
                put_id,
                shard,
                leaf,
                t0: 0,
                c0: 0,
                active: false,
            }
        }
    }
}

impl Drop for SyncGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Some(c) = collector() {
            let t1 = c.origin.elapsed().as_nanos() as u64;
            c.active_syncs.fetch_sub(1, Ordering::AcqRel);
            record_span(
                self.kind,
                self.put_id,
                self.shard,
                self.leaf,
                self.t0,
                t1,
                self.c0,
                true,
            );
        }
    }
}

pub(crate) struct PhaseGuard {
    kind: &'static str,
    put_id: u64,
    shard: u8,
    leaf: u8,
    t0: u64,
    active: bool,
}

impl PhaseGuard {
    pub(crate) fn start(kind: &'static str, put_id: u64, shard: u8, leaf: u8) -> Self {
        if let Some(c) = collector() {
            let t0 = c.origin.elapsed().as_nanos() as u64;
            Self {
                kind,
                put_id,
                shard,
                leaf,
                t0,
                active: true,
            }
        } else {
            Self {
                kind,
                put_id,
                shard,
                leaf,
                t0: 0,
                active: false,
            }
        }
    }
}

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Some(c) = collector() {
            let t1 = c.origin.elapsed().as_nanos() as u64;
            record_span(
                self.kind,
                self.put_id,
                self.shard,
                self.leaf,
                self.t0,
                t1,
                0,
                false,
            );
        }
    }
}

pub(crate) fn finish() {
    let Some(c) = collector() else {
        return;
    };
    let Ok(events) = c.events.lock() else {
        return;
    };
    if events.is_empty() {
        return;
    }
    let Ok(file) = File::create(&c.path) else {
        return;
    };
    let mut w = BufWriter::new(file);
    for e in events.iter() {
        let _ = writeln!(
            w,
            "{{\"k\":\"{}\",\"p\":{},\"s\":{},\"l\":{},\"t0\":{},\"t1\":{},\"c0\":{},\"sync\":{}}}",
            e.kind, e.put_id, e.shard, e.leaf, e.t0, e.t1, e.c0, e.sync
        );
    }
    let _ = w.flush();
}
