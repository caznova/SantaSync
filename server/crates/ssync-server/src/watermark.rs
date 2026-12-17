//! Configurable disk-low watermark warnings (the `disk_warning_bytes` of the
//! ops config's `[disk]` table). A best-effort cached sample of process-available
//! bytes (`f_bavail * f_frsize`, minimum of the journal and blob mounts) drives
//! a `disabled | unknown | ok | low` state with hysteresis. Warning samples are
//! **not** admission data: the hard floor, reservations and ENOSPC handling in
//! `space.rs` are untouched, and a low or unknown warning never changes health,
//! write eligibility or a status code.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::opsconfig::{Disk, WATERMARK_CLEAR};

/// Sample no more often than this per scope; a sample older than `STALE` is
/// `unknown` with null bytes.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(30);
const STALE: Duration = Duration::from_secs(90);
/// While observed low, emit at most one reminder per this interval.
const REMINDER: Duration = Duration::from_secs(900);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Disabled,
    Unknown,
    Ok,
    Low,
}

impl State {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Unknown => "unknown",
            Self::Ok => "ok",
            Self::Low => "low",
        }
    }
}

pub(crate) trait Sampler: Send + Sync {
    fn available(&self) -> std::io::Result<u64>;
}

/// Real sampler over the journal and blob mounts under the data root.
pub(crate) struct FsSampler {
    pub(crate) journal: std::path::PathBuf,
    pub(crate) blobs: std::path::PathBuf,
}

impl Sampler for FsSampler {
    fn available(&self) -> std::io::Result<u64> {
        crate::space::available(&self.journal, &self.blobs)
    }
}

/// Best-effort live snapshot for stats and event emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) state: State,
    /// Cached available bytes; `None` when disabled or unknown.
    pub(crate) available: Option<u64>,
    /// Whole-second monotonic age of the cached sample.
    pub(crate) age_s: Option<u64>,
    pub(crate) threshold: u64,
    /// `Some(previous)` when this observation changed the state.
    pub(crate) transition_from: Option<State>,
    /// A 15-minute low reminder is due for emission on this observation.
    pub(crate) reminder: bool,
}

struct Sample {
    bytes: u64,
    at: Instant,
}

struct Inner {
    state: State,
    last: Option<Sample>,
    /// At most one sample request in flight.
    sampling: bool,
    last_notice: Option<Instant>,
    transitions: u64,
}

pub(crate) struct Watermark {
    threshold: u64,
    sampler: Box<dyn Sampler>,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
    inner: Mutex<Inner>,
}

impl Watermark {
    pub(crate) fn new(disk: Disk, sampler: Box<dyn Sampler>) -> Self {
        Self::with_clock(disk, sampler, Box::new(Instant::now))
    }

    pub(crate) fn with_clock(
        disk: Disk,
        sampler: Box<dyn Sampler>,
        clock: Box<dyn Fn() -> Instant + Send + Sync>,
    ) -> Self {
        let enabled = disk.warning_bytes != 0;
        Self {
            threshold: disk.warning_bytes,
            sampler,
            clock,
            inner: Mutex::new(Inner {
                state: if enabled {
                    State::Unknown
                } else {
                    State::Disabled
                },
                last: None,
                sampling: false,
                last_notice: None,
                transitions: 0,
            }),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.threshold != 0
    }

    /// Current state and cached sample, sampling best-effort when due (at
    /// most once per interval, one in flight). The sampler is a cheap statvfs
    /// pair kept inline so interval and in-flight guarantees hold without a
    /// background task; it never blocks on more than those syscalls. Sample
    /// errors and stale samples report `unknown` with null bytes; the last
    /// known state is retained between the enter and clear thresholds.
    pub(crate) fn observe(&self) -> Snapshot {
        let now = (self.clock)();
        if !self.enabled() {
            return Snapshot {
                state: State::Disabled,
                available: None,
                age_s: None,
                threshold: self.threshold,
                transition_from: None,
                reminder: false,
            };
        }
        let mut inner = self.inner.lock().unwrap();
        let due = match &inner.last {
            None => true,
            Some(s) => now.duration_since(s.at) >= SAMPLE_INTERVAL,
        };
        if due && !inner.sampling {
            inner.sampling = true;
            let result = self.sampler.available();
            inner.sampling = false;
            match result {
                Ok(bytes) => inner.last = Some(Sample { bytes, at: now }),
                // A sample error makes the state unknown; keep the entry so
                // the next observation can sample again after the interval.
                Err(_) => inner.last = None,
            }
        }
        let (sampled, age) = match &inner.last {
            None => (None, None),
            Some(s) => {
                let age = now.duration_since(s.at);
                if age > STALE {
                    (None, None)
                } else {
                    (Some(s.bytes), Some(age.as_secs()))
                }
            }
        };
        let previous = inner.state;
        let state = match sampled {
            None => State::Unknown,
            Some(bytes) => {
                // Enter low at the threshold; stay low until the sample
                // crosses the clear margin (hysteresis).
                if bytes <= self.threshold
                    || (previous == State::Low && bytes < self.threshold + WATERMARK_CLEAR)
                {
                    State::Low
                } else {
                    State::Ok
                }
            }
        };
        let mut reminder = false;
        if state != previous {
            inner.state = state;
            inner.transitions += 1;
            // Entering low arms the reminder window from the transition.
            inner.last_notice = Some(now);
        } else if state == State::Low {
            let due = inner
                .last_notice
                .is_none_or(|t| now.duration_since(t) >= REMINDER);
            if due {
                inner.last_notice = Some(now);
                reminder = true;
            }
        }
        Snapshot {
            state: inner.state,
            available: sampled,
            age_s: age,
            threshold: self.threshold,
            transition_from: (state != previous).then_some(previous),
            reminder,
        }
    }

    #[allow(dead_code)] // ops diagnostics (possible follow-up)
    pub(crate) fn transitions(&self) -> u64 {
        self.inner.lock().unwrap().transitions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fake {
        bytes: std::sync::Arc<AtomicU64>,
        fail: std::sync::Arc<AtomicU64>,
    }
    impl Sampler for Fake {
        fn available(&self) -> std::io::Result<u64> {
            if self.fail.load(Ordering::Relaxed) != 0 {
                Err(std::io::Error::other("statvfs unavailable"))
            } else {
                Ok(self.bytes.load(Ordering::Relaxed))
            }
        }
    }

    fn wm(
        threshold: u64,
    ) -> (
        Watermark,
        std::sync::Arc<AtomicU64>,
        std::sync::Arc<Mutex<Instant>>,
        std::sync::Arc<AtomicU64>,
    ) {
        let bytes = std::sync::Arc::new(AtomicU64::new(threshold + 1));
        let clock_at = std::sync::Arc::new(Mutex::new(Instant::now()));
        let fail = std::sync::Arc::new(AtomicU64::new(0));
        let clock2 = clock_at.clone();
        let w = Watermark::with_clock(
            Disk {
                warning_bytes: threshold,
            },
            Box::new(Fake {
                bytes: bytes.clone(),
                fail: fail.clone(),
            }),
            Box::new(move || *clock2.lock().unwrap()),
        );
        (w, bytes, clock_at, fail)
    }

    #[test]
    fn disabled_when_threshold_zero() {
        let (w, _, _, _) = wm(0);
        let snap = w.observe();
        assert_eq!(snap.state, State::Disabled);
        assert_eq!(snap.available, None);
        assert_eq!(snap.threshold, 0);
    }

    #[test]
    fn hysteresis_retains_low_until_clear_margin() {
        let threshold = 256 << 20; // valid (> floor)
        let (w, bytes, clock, _) = wm(threshold);
        // Above threshold => ok.
        assert_eq!(w.observe().state, State::Ok);
        // Drop to threshold => low, with a recorded transition.
        bytes.store(threshold, Ordering::Relaxed);
        *clock.lock().unwrap() += Duration::from_secs(31);
        let snap = w.observe();
        assert_eq!(snap.state, State::Low);
        assert_eq!(snap.transition_from, Some(State::Ok));
        assert_eq!(snap.available, Some(threshold));
        // Rise to just below the clear margin: retain low, no transition.
        bytes.store(threshold + (WATERMARK_CLEAR / 2), Ordering::Relaxed);
        *clock.lock().unwrap() += Duration::from_secs(31);
        let snap = w.observe();
        assert_eq!(snap.state, State::Low);
        assert_eq!(snap.transition_from, None);
        // Cross the clear margin => ok.
        bytes.store(threshold + WATERMARK_CLEAR + 1, Ordering::Relaxed);
        *clock.lock().unwrap() += Duration::from_secs(31);
        let snap = w.observe();
        assert_eq!(snap.state, State::Ok);
        assert_eq!(snap.transition_from, Some(State::Low));
    }

    #[test]
    fn samples_are_interval_bound_and_errors_report_unknown() {
        let threshold = 256 << 20;
        let (w, bytes, clock, fail) = wm(threshold);
        assert_eq!(w.observe().state, State::Ok);
        // Within the interval the cached sample is reused (no resample even
        // though the fake value changed).
        bytes.store(0, Ordering::Relaxed);
        assert_eq!(w.observe().state, State::Ok);
        // Past the interval the new (low) value is observed.
        *clock.lock().unwrap() += Duration::from_secs(31);
        let snap = w.observe();
        assert_eq!(snap.state, State::Low);
        assert_eq!(snap.available, Some(0));
        // A sampler error reports unknown with null bytes but retains the
        // last known state (low) until a sample succeeds again.
        fail.store(1, Ordering::Relaxed);
        *clock.lock().unwrap() += Duration::from_secs(31);
        let snap = w.observe();
        assert_eq!(snap.state, State::Unknown);
        assert_eq!(snap.available, None);
        assert_eq!(snap.age_s, None);
        // Recovery: the next successful sample re-enters low.
        fail.store(0, Ordering::Relaxed);
        *clock.lock().unwrap() += Duration::from_secs(31);
        let snap = w.observe();
        assert_eq!(snap.state, State::Low);
        assert_eq!(snap.transition_from, Some(State::Unknown));
    }

    #[test]
    fn reminders_fire_at_most_once_per_fifteen_minutes_while_low() {
        let threshold = 256 << 20;
        let (w, bytes, clock, _) = wm(threshold);
        assert_eq!(w.observe().state, State::Ok);
        bytes.store(threshold, Ordering::Relaxed);
        *clock.lock().unwrap() += Duration::from_secs(31);
        let snap = w.observe();
        assert_eq!(snap.state, State::Low);
        // The transition itself is the first emission; no reminder yet.
        assert!(!snap.reminder);
        // 850 s after the transition: still inside the reminder window.
        *clock.lock().unwrap() += Duration::from_secs(850);
        assert!(!w.observe().reminder);
        // 895 s after the transition: still inside.
        *clock.lock().unwrap() += Duration::from_secs(45);
        assert!(!w.observe().reminder);
        // 905 s after the transition while still low: exactly one reminder.
        *clock.lock().unwrap() += Duration::from_secs(10);
        assert!(w.observe().reminder);
        // And not again immediately.
        assert!(!w.observe().reminder);
    }
}
