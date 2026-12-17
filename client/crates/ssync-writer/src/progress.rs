use std::path::{Path, PathBuf};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

/// Scanner totals, files/bytes processed (including unchanged files), and current I/O.
/// `bytes_read` includes retries; `bytes_per_second` is the average source read rate.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    /// False during initial setup/scan, when no truthful denominator is available yet.
    pub totals_known: bool,
    pub files_total: u64,
    pub bytes_total: u64,
    pub files_done: u64,
    pub bytes_done: u64,
    pub bytes_read: u64,
    pub bytes_per_second: f64,
    pub current_file: Option<PathBuf>,
    pub current_bytes: u64,
    /// Counts from authenticated log records acknowledged this run (including pending recovery).
    pub files_acked: u64,
    pub bytes_acked: u64,
    pub thumbnails_acked: u64,
}

pub(crate) struct Meter<'a> {
    progress: Mutex<Progress>,
    start: Instant,
    notify: &'a (dyn Fn(&Progress) + Sync),
}

impl Meter<'_> {
    pub fn update(&self, change: impl FnOnce(&mut Progress)) {
        let mut p = self.progress.lock().expect("progress callback panicked");
        change(&mut p);
        p.bytes_per_second = p.bytes_read as f64 / self.start.elapsed().as_secs_f64().max(0.001);
        (self.notify)(&p);
    }
}

/// One path's high-water mark. Credit each byte in the scan exactly once even when an
/// attempt is retried, the file grows, or callbacks from different workers interleave.
pub(crate) struct FileProgress<'a> {
    meter: &'a Meter<'a>,
    path: &'a Path,
    size: u64,
    credited: u64,
}
impl<'a> FileProgress<'a> {
    pub fn new(meter: &'a Meter<'a>, path: &'a Path, size: u64) -> Self {
        Self {
            meter,
            path,
            size,
            credited: 0,
        }
    }
    pub fn read(&mut self, len: u64, offset: u64) {
        let next = offset.min(self.size).max(self.credited);
        self.meter.update(|p| {
            p.bytes_read += len;
            p.bytes_done += next - self.credited;
            p.current_file = Some(self.path.to_owned());
            p.current_bytes = offset;
        });
        self.credited = next;
    }
    pub fn finish(self) {
        self.meter.update(|p| {
            p.files_done += 1;
            p.bytes_done += self.size - self.credited;
            p.current_file = None;
            p.current_bytes = 0;
        });
    }
}

/// A slow blocking remote or media decoder must not suppress the ten-second heartbeat.
/// The channel disconnects on unwind too. Never call the callback concurrently.
pub(crate) fn measured<T>(
    notify: &(dyn Fn(&Progress) + Sync),
    run: impl FnOnce(&Meter<'_>) -> T,
) -> T {
    let meter = Meter {
        progress: Mutex::new(Progress::default()),
        start: Instant::now(),
        notify,
    };
    std::thread::scope(|scope| {
        let (stop, rx) = mpsc::channel::<()>();
        let beat = &meter;
        scope.spawn(move || {
            while rx.recv_timeout(Duration::from_secs(9)) == Err(mpsc::RecvTimeoutError::Timeout) {
                beat.update(|_| {});
            }
        });
        let result = run(&meter);
        drop(stop);
        result
    })
}
