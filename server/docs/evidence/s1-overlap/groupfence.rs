// Bare-metal APFS probe: per-file/per-directory F_FULLFSYNC fences versus one
// volume-wide fsync_volume_np(FULLSYNC|WAIT) per cohort. No server code.
// Usage: groupfence <scratch_dir> <cost_only|full>
use std::{
    fs::{self, File, OpenOptions},
    os::unix::io::AsRawFd,
    sync::{
        Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

extern "C" {
    fn fsync_volume_np(fd: i32, flags: i32) -> i32;
}
const F_FULLFSYNC: i32 = 51;
const SYNC_VOLUME_FULLSYNC: i32 = 0x01;
const SYNC_VOLUME_WAIT: i32 = 0x02;

fn fullfsync(f: &File) {
    unsafe {
        let mut r;
        loop {
            r = libc_fcntl(f.as_raw_fd(), F_FULLFSYNC);
            if r != -1 || std::io::Error::last_os_error().raw_os_error() != Some(4) {
                break;
            }
        }
        if r == -1 {
            panic!("F_FULLFSYNC: {}", std::io::Error::last_os_error());
        }
    }
}
extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}
#[allow(non_snake_case)]
unsafe fn libc_fcntl(fd: i32, cmd: i32) -> i32 {
    fcntl(fd, cmd)
}
fn vol_sync(dir: &File) {
    // fsync_volume_np on a directory fd of the volume: FULLSYNC | WAIT
    let r = unsafe { fsync_volume_np(dir.as_raw_fd(), SYNC_VOLUME_FULLSYNC | SYNC_VOLUME_WAIT) };
    if r == -1 {
        panic!("fsync_volume_np: {}", std::io::Error::last_os_error());
    }
}
fn sync_dir(p: &std::path::Path) {
    fullfsync(&File::open(p).unwrap());
}

struct Stats {
    sync_calls: AtomicU64,  // F_FULLFSYNC calls
    sync_ns: AtomicU64,     // their total time
    vol_calls: AtomicU64,   // fsync_volume_np calls
    vol_ns: AtomicU64,
    items: AtomicU64,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Fresh3Fence,
    Mature2Fence,
    FreshVolumeGroup,
    FreshVolumeSingle,
    FreshVolumeNoStageSync,
}

fn item(root: &std::path::Path, w: usize, i: usize, mode: Mode, precreated: bool) {
    let tmp = root.join("tmp");
    let parent = root.join(format!("p{w}"));
    let leaf = parent.join(format!("l{i}"));
    // tmp file: create, write 96 KiB, link, unlink original (as the server stages)
    let orig = tmp.join(format!(".ssync-{w}-{i}"));
    let data = vec![0x5a_u8; 96 * 1024];
    let mut f = OpenOptions::new().create_new(true).write(true).open(&orig).unwrap();
    f.write_all(&data).unwrap();
    let link = tmp.join(format!(".ssync-{w}-{i}.upload"));
    fs::hard_link(&orig, &link).unwrap();
    fs::remove_file(&orig).unwrap();
    let t0 = Instant::now();
    if mode != Mode::FreshVolumeNoStageSync {
        fullfsync(&f);
    }
    STATS.sync_calls.fetch_add(1, Ordering::Relaxed);
    STATS.sync_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
    drop(f);
    let t1 = Instant::now();
    if mode == Mode::Fresh3Fence {
        fs::create_dir(&leaf).unwrap();
        sync_dir(&parent);
        STATS.sync_calls.fetch_add(1, Ordering::Relaxed);
        STATS.sync_ns.fetch_add(t1.elapsed().as_nanos() as u64, Ordering::Relaxed);
    } else if !precreated && mode != Mode::Mature2Fence {
        fs::create_dir(&leaf).unwrap();
    }
    let dest = leaf.join(format!("{w}-{i}"));
    fs::rename(&link, &dest).unwrap();
    match mode {
        Mode::Fresh3Fence | Mode::Mature2Fence => {
            let t = Instant::now();
            sync_dir(&leaf);
            STATS.sync_calls.fetch_add(1, Ordering::Relaxed);
            STATS.sync_ns.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        Mode::FreshVolumeSingle => {
            let d = File::open(root).unwrap();
            let t = Instant::now();
            vol_sync(&d);
            STATS.vol_calls.fetch_add(1, Ordering::Relaxed);
            STATS.vol_ns.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        Mode::FreshVolumeGroup | Mode::FreshVolumeNoStageSync => {
            cohort(root);
        }
    }
    STATS.items.fetch_add(1, Ordering::Relaxed);
}

static STATS: Stats = Stats {
    sync_calls: AtomicU64::new(0),
    sync_ns: AtomicU64::new(0),
    vol_calls: AtomicU64::new(0),
    vol_ns: AtomicU64::new(0),
    items: AtomicU64::new(0),
};
static COHORT: Mutex<(u64, u64)> = Mutex::new((0, 0)); // (ready, generation)
static GEN: Condvar = Condvar::new();
static COHORT_SIZE: AtomicU64 = AtomicU64::new(16);

fn cohort(root: &std::path::Path) {
    let mut g = COHORT.lock().unwrap();
    g.0 += 1;
    let my_gen = g.1;
    if g.0 >= COHORT_SIZE.load(Ordering::Relaxed) {
        g.0 = 0;
        g.1 += 1;
        drop(g);
        let d = File::open(root).unwrap();
        let t = Instant::now();
        vol_sync(&d);
        STATS.vol_calls.fetch_add(1, Ordering::Relaxed);
        STATS.vol_ns.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        GEN.notify_all();
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut g2 = g;
    loop {
        let (ng, timeout) = GEN
            .wait_timeout(g2, deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        g2 = ng;
        if g2.1 != my_gen || timeout.timed_out() {
            if timeout.timed_out() && g2.1 == my_gen {
                eprintln!("cohort wait timed out");
            }
            break;
        }
    }
}

use std::io::Write;
fn pct(v: &mut Vec<f64>, p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 - 1.0) * p) as usize]
}
fn run(mode: Mode, workers: usize, items_per_worker: usize, root: &std::path::Path) {
    STATS.sync_calls.store(0, Ordering::Relaxed);
    STATS.sync_ns.store(0, Ordering::Relaxed);
    STATS.vol_calls.store(0, Ordering::Relaxed);
    STATS.vol_ns.store(0, Ordering::Relaxed);
    STATS.items.store(0, Ordering::Relaxed);
    COHORT_SIZE.store(workers.min(16) as u64, Ordering::Relaxed);
    *COHORT.lock().unwrap() = (0, 0);
    // fresh tree per run
    let run_root = root.join(format!("run-{:?}-{workers}", mode));
    if run_root.exists() {
        fs::remove_dir_all(&run_root).unwrap();
    }
    fs::create_dir_all(run_root.join("tmp")).unwrap();
    let precreated = mode == Mode::Mature2Fence;
    for w in 0..workers {
        let p = run_root.join(format!("p{w}"));
        fs::create_dir_all(&p).unwrap();
        if precreated {
            for i in 0..items_per_worker {
                fs::create_dir_all(p.join(format!("l{i}"))).unwrap();
            }
        }
    }
    sync_dir(&run_root);
    let t0 = Instant::now();
    let handles: Vec<_> = (0..workers)
        .map(|w| {
            let r = run_root.clone();
            thread::spawn(move || {
                for i in 0..items_per_worker {
                    item(&r, w, i, mode, precreated);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let wall = t0.elapsed().as_secs_f64();
    let sc = STATS.sync_calls.load(Ordering::Relaxed) as f64;
    let sn = STATS.sync_ns.load(Ordering::Relaxed) as f64 / 1e6;
    let vc = STATS.vol_calls.load(Ordering::Relaxed) as f64;
    let vn = STATS.vol_ns.load(Ordering::Relaxed) as f64 / 1e6;
    let items = STATS.items.load(Ordering::Relaxed) as f64;
    let total_syncs = sc + vc;
    println!(
        "{{\"mode\":\"{:?}\",\"workers\":{},\"items\":{},\"wall_s\":{:.3},\"items_per_s\":{:.2},\"sync_calls_per_item\":{:.3},\"syncs_per_s\":{:.2},\"fullfsync_calls\":{},\"fullfsync_mean_ms\":{:.3},\"vol_sync_calls\":{},\"vol_sync_mean_ms\":{:.3},\"sync_time_per_item_ms\":{:.3}}}",
        mode,
        workers,
        items as usize,
        wall,
        items / wall,
        total_syncs / items,
        total_syncs / wall,
        sc as usize,
        if sc > 0.0 { sn / sc } else { 0.0 },
        vc as usize,
        if vc > 0.0 { vn / vc } else { 0.0 },
        (sn + vn) / items
    );
    fs::remove_dir_all(&run_root).unwrap();
}

fn cost(root: &std::path::Path) {
    // Quiet, single thread: cost of each primitive after writing one 96 KiB file.
    let n = 40;
    let d = File::open(root).unwrap();
    let mut a = Vec::new();
    let mut b = Vec::new();
    let mut c = Vec::new();
    for i in 0..n {
        let p = root.join(format!("cost-{i}"));
        let mut f = File::create(&p).unwrap();
        f.write_all(&vec![1u8; 96 * 1024]).unwrap();
        let t = Instant::now();
        fullfsync(&f);
        a.push(t.elapsed().as_secs_f64() * 1e3);
        drop(f);
        let p2 = root.join(format!("cost2-{i}"));
        let mut f2 = File::create(&p2).unwrap();
        f2.write_all(&vec![2u8; 96 * 1024]).unwrap();
        let t = Instant::now();
        vol_sync(&d);
        b.push(t.elapsed().as_secs_f64() * 1e3);
        drop(f2);
        // plain fsync(2) for reference: data to the device, not necessarily to platter
        let p4 = root.join(format!("cost4-{i}"));
        let mut f4 = File::create(&p4).unwrap();
        f4.write_all(&vec![4u8; 96 * 1024]).unwrap();
        let t = Instant::now();
        unsafe {
            fsync_(f4.as_raw_fd());
        }
        c.push(t.elapsed().as_secs_f64() * 1e3);
        drop(f4);
    }
    // nothing-dirty volume sync cost
    let mut z = Vec::new();
    for _ in 0..n {
        let t = Instant::now();
        vol_sync(&d);
        z.push(t.elapsed().as_secs_f64() * 1e3);
    }
    for i in 0..n {
        let _ = fs::remove_file(root.join(format!("cost-{i}")));
        let _ = fs::remove_file(root.join(format!("cost2-{i}")));
        let _ = fs::remove_file(root.join(format!("cost4-{i}")));
    }
    println!(
        "{{\"probe\":\"cost_after_96kib_write_quiet\",\"n\":{},\"fullfsync_ms\":{{\"mean\":{:.3},\"p50\":{:.3},\"p90\":{:.3}}},\"fsync_volume_fullsync_wait_ms\":{{\"mean\":{:.3},\"p50\":{:.3},\"p90\":{:.3}}},\"fsync2_ms\":{{\"mean\":{:.3},\"p50\":{:.3},\"p90\":{:.3}}},\"vol_sync_nothing_dirty_ms\":{{\"mean\":{:.3},\"p50\":{:.3}}}}}",
        n,
        a.iter().sum::<f64>() / n as f64,
        pct(&mut a.clone(), 0.5),
        pct(&mut a.clone(), 0.9),
        b.iter().sum::<f64>() / n as f64,
        pct(&mut b.clone(), 0.5),
        pct(&mut b.clone(), 0.9),
        c.iter().sum::<f64>() / n as f64,
        pct(&mut c.clone(), 0.5),
        pct(&mut c.clone(), 0.9),
        z.iter().sum::<f64>() / n as f64,
        pct(&mut z.clone(), 0.5)
    );
}
extern "C" {
    fn fsync(fd: i32) -> i32;
}
#[allow(non_snake_case)]
unsafe fn fsync_(fd: i32) -> i32 {
    fsync(fd)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let root = std::path::PathBuf::from(&args[1]);
    let cost_only = args.get(2).map(|s| s == "cost_only").unwrap_or(false);
    // sanity: the primitive works on a directory fd of this volume
    {
        let d = File::open(&root).unwrap();
        let r = unsafe { fsync_volume_np(d.as_raw_fd(), SYNC_VOLUME_FULLSYNC | SYNC_VOLUME_WAIT) };
        if r == -1 {
            eprintln!("fsync_volume_np on dir fd failed: {}", std::io::Error::last_os_error());
            std::process::exit(2);
        }
    }
    cost(&root);
    if cost_only {
        return;
    }
    let only = args.get(3).cloned();
    for mode in [Mode::Fresh3Fence, Mode::Mature2Fence, Mode::FreshVolumeGroup, Mode::FreshVolumeSingle, Mode::FreshVolumeNoStageSync] {
        if only.as_deref() == Some("nostage") && mode != Mode::FreshVolumeNoStageSync { continue; }
        for w in [1usize, 4, 16] {
            run(mode, w, 240 / w, &root);
        }
    }
}
