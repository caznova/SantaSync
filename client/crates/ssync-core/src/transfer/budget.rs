//! Cooperative, aggregate byte budgets. Only remote blob traffic is charged, never cache hits.
use super::*;
use std::time::{Duration, Instant};

const SLICE: Duration = Duration::from_millis(25);
#[derive(Default)]
pub(crate) struct Limits {
    pub upload: Budget,
    pub download: Budget,
}
#[derive(Default)]
pub(crate) struct Budget(Mutex<Bucket>);
#[derive(Default)]
struct Bucket {
    bps: u64,
    last: Option<Instant>,
}
impl Budget {
    fn set(&self, bps: u64) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Bucket { bps, last: None };
    }
    pub fn charge(&self, bytes: u64, check: impl Fn() -> Result<()>) -> Result<()> {
        let mut remaining = bytes as f64;
        while remaining > 0.0 {
            check()?;
            let delay = {
                let mut b = self.0.lock().unwrap_or_else(|e| e.into_inner());
                if b.bps == 0 {
                    return Ok(());
                }
                let rate = b.bps as f64;
                let now = Instant::now();
                // Discard idle credit; at most two slices accrue between observations.
                let credit = b.last.replace(now).map_or(0.0, |t| {
                    now.duration_since(t).min(SLICE * 2).as_secs_f64() * rate
                });
                remaining -= credit;
                if remaining <= 0.0 {
                    return Ok(());
                }
                Duration::from_secs_f64((remaining / rate).min(SLICE.as_secs_f64()))
            };
            std::thread::sleep(delay);
        }
        Ok(())
    }
}
impl Vault {
    pub fn set_transfer_limits(&self, max_upload_bps: u64, max_download_bps: u64) -> Result<()> {
        let _session = self.unlocked()?;
        self.limits.upload.set(max_upload_bps);
        self.limits.download.set(max_download_bps);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Barrier,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn bandwidth_cap_is_aggregate_across_workers() {
        let budget = Budget::default();
        budget.set(20_000);
        let barrier = Barrier::new(3);
        let start = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    barrier.wait();
                    budget.charge(4_000, || Ok(())).unwrap();
                });
            }
            barrier.wait();
        });
        // Each worker alone would take 200ms; two must share one 20kB/s cap.
        assert!(start.elapsed() >= Duration::from_millis(380));
    }

    #[test]
    fn bandwidth_wait_observes_cancellation_and_live_unlimited_update() {
        let budget = Budget::default();
        budget.set(1);
        let cancel = AtomicBool::new(false);
        let barrier = Barrier::new(2);
        std::thread::scope(|s| {
            let worker = s.spawn(|| {
                barrier.wait();
                budget.charge(u64::MAX, || {
                    if cancel.load(Ordering::Acquire) {
                        Err(SsyncError::Cancelled)
                    } else {
                        Ok(())
                    }
                })
            });
            barrier.wait();
            cancel.store(true, Ordering::Release);
            assert_eq!(worker.join().unwrap(), Err(SsyncError::Cancelled));
        });
        std::thread::scope(|s| {
            let worker = s.spawn(|| {
                barrier.wait();
                budget.charge(u64::MAX, || Ok(()))
            });
            barrier.wait();
            budget.set(0);
            worker.join().unwrap().unwrap();
        });
    }
}
