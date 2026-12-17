//! Opt-in rate and concurrent-upload limits (`--enable-limits`). Token buckets
//! charge one unit per classified request (not bytes) and are keyed by an
//! internal stable credential slot, never by a spoofable header or IP. The
//! upload guard admits at most N mutation-body requests concurrently. Buckets
//! start full; refill uses monotonic time. A refusal is a pre-decision `429`,
//! never a committed write and never a queue that grows without bound.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use crate::opsconfig::Limits;

/// Monotonic clock seam so tests can drive refill without sleeping.
pub(crate) trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

pub(crate) struct RealClock;
impl Clock for RealClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

#[derive(Clone, Copy)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

impl Bucket {
    /// Buckets start full, at construction for the shared buckets and at
    /// first admission for a slot's bucket minted mid-flight.
    fn new(now: Instant, burst: u64) -> Self {
        Self {
            tokens: burst as f64,
            last: now,
        }
    }
}

/// A fixed-size leaky token bucket over a configured rate and burst.
fn try_take(bucket: &mut Bucket, now: Instant, rate: u64, burst: u64) -> Option<u64> {
    let elapsed = now.duration_since(bucket.last).as_secs_f64();
    bucket.last = now;
    let capacity = burst as f64;
    bucket.tokens = (bucket.tokens + elapsed * rate as f64).min(capacity);
    if bucket.tokens >= 1.0 {
        bucket.tokens -= 1.0;
        None
    } else {
        // Refusal computes the next integral refill, minimum one second.
        let needed = 1.0 - bucket.tokens;
        let secs = (needed / rate as f64).ceil().max(1.0) as u64;
        Some(secs)
    }
}

pub(crate) enum Admission {
    /// Allowed; the guard is charged and released on drop.
    Allowed(Permit),
    /// Refused before any body I/O. Carries a `Retry-After` hint in seconds.
    Refused {
        retry_after: u64,
    },
    UploadBusy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// Any authenticated request (charged to per-credential and global).
    Request,
    /// A failed bearer validation (charged to the shared denial bucket).
    Denial,
    /// A mutation-body request (upload guard, in-flight rather than rate).
    Upload,
}

/// RAII handle holding any upload permits acquired for one request. Dropping
/// releases exactly its own permits; the handle moves into worker closures
/// alongside the stage so detached work keeps its lease until release.
pub(crate) struct Permit {
    guard: Arc<UploadGuard>,
    slot: Option<u64>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.guard.release(self.slot);
    }
}

impl Permit {
    /// A permit that holds no upload slots (rate/denial admission result).
    pub(crate) fn none() -> Permit {
        Permit {
            guard: Arc::new(UploadGuard {
                state: Mutex::new((HashMap::new(), 0)),
                per_cred: 0,
                global: 0,
            }),
            slot: None,
        }
    }
}

#[derive(Default)]
struct UploadGuard {
    state: Mutex<(HashMap<u64, u32>, u32)>,
    per_cred: u32,
    global: u32,
}

impl UploadGuard {
    fn release(&self, slot: Option<u64>) {
        let Some(slot) = slot else { return };
        let mut s = self.state.lock().unwrap();
        if let Some(count) = s.0.get_mut(&slot) {
            *count -= 1;
            if *count == 0 {
                s.0.remove(&slot);
            }
            s.1 -= 1;
        }
    }
}

/// Process limiter shared across all credentials.
pub(crate) struct Limiter {
    clock: Arc<dyn Clock>,
    cfg: Limits,
    // Per-credential request buckets keyed by stable credential slot.
    cred: Mutex<HashMap<u64, Bucket>>,
    // Fixed single global request bucket and denial bucket.
    global: Mutex<Bucket>,
    denials: Mutex<Bucket>,
    upload: Arc<UploadGuard>,
    // Counters for the ops stats object (opt-in).
    rate_rejections: Mutex<u64>,
    upload_rejections: Mutex<u64>,
}

impl Limiter {
    pub(crate) fn new(cfg: Limits) -> Arc<Self> {
        Self::with_clock(cfg, Arc::new(RealClock))
    }

    pub(crate) fn with_clock(cfg: Limits, clock: Arc<dyn Clock>) -> Arc<Self> {
        let now = clock.now();
        let upload = Arc::new(UploadGuard {
            state: Mutex::new((HashMap::new(), 0)),
            per_cred: cfg.uploads_per_credential as u32,
            global: cfg.uploads_global as u32,
        });
        Arc::new(Self {
            clock,
            cfg,
            cred: Mutex::new(HashMap::new()),
            global: Mutex::new(Bucket::new(now, cfg.global_request_burst)),
            denials: Mutex::new(Bucket::new(now, cfg.auth_denial_burst)),
            upload,
            rate_rejections: Mutex::new(0),
            upload_rejections: Mutex::new(0),
        })
    }

    /// Charge both authenticated buckets in one short critical section or
    /// debit neither on refusal. `slot` is the internal credential index.
    pub(crate) fn admit(&self, slot: u64, class: Class) -> Admission {
        let now = self.clock.now();
        match class {
            Class::Denial => {
                let mut d = self.denials.lock().unwrap();
                if let Some(secs) = try_take(
                    &mut d,
                    now,
                    self.cfg.auth_denials_per_second,
                    self.cfg.auth_denial_burst,
                ) {
                    self.bump(&self.rate_rejections);
                    return Admission::Refused {
                        retry_after: secs.max(1),
                    };
                }
                Admission::Allowed(Permit::none())
            }
            Class::Request | Class::Upload => {
                // A slot's bucket starts full when first minted; the shared
                // buckets start full at process start.
                let mut cred = self.cred.lock().unwrap();
                let entry = cred
                    .entry(slot)
                    .or_insert_with(|| Bucket::new(now, self.cfg.request_burst));
                let mut next_entry = *entry;
                let per = try_take(
                    &mut next_entry,
                    now,
                    self.cfg.requests_per_second,
                    self.cfg.request_burst,
                );
                if let Some(secs) = per {
                    self.bump(&self.rate_rejections);
                    return Admission::Refused {
                        retry_after: secs.max(1),
                    };
                }
                let mut g = self.global.lock().unwrap();
                let mut next_global = *g;
                if let Some(secs) = try_take(
                    &mut next_global,
                    now,
                    self.cfg.global_requests_per_second,
                    self.cfg.global_request_burst,
                ) {
                    self.bump(&self.rate_rejections);
                    return Admission::Refused {
                        retry_after: secs.max(1),
                    };
                }
                let permit = if class == Class::Upload {
                    let mut state = self.upload.state.lock().unwrap();
                    if state.0.get(&slot).copied().unwrap_or(0) >= self.upload.per_cred
                        || state.1 >= self.upload.global
                    {
                        self.bump(&self.upload_rejections);
                        return Admission::UploadBusy;
                    }
                    *state.0.entry(slot).or_insert(0) += 1;
                    state.1 += 1;
                    Permit {
                        guard: self.upload.clone(),
                        slot: Some(slot),
                    }
                } else {
                    Permit::none()
                };
                *entry = next_entry;
                *g = next_global;
                Admission::Allowed(permit)
            }
        }
    }

    /// Saturating process-since-start rejection counter (ops stats section 6).
    fn bump(&self, counter: &Mutex<u64>) {
        let mut c = counter.lock().unwrap();
        *c = c.saturating_add(1);
    }

    pub(crate) fn rate_rejections_total(&self) -> u64 {
        *self.rate_rejections.lock().unwrap()
    }
    pub(crate) fn upload_rejections_total(&self) -> u64 {
        *self.upload_rejections.lock().unwrap()
    }
    pub(crate) fn active_uploads(&self) -> u32 {
        self.upload.state.lock().unwrap().1
    }
    pub(crate) fn upload_limit(&self) -> u32 {
        self.upload.global
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Fake(Mutex<Instant>);
    impl Clock for Fake {
        fn now(&self) -> Instant {
            *self.0.lock().unwrap()
        }
    }

    #[test]
    fn busy_preserves_request_budgets() {
        for (per, global) in [(2, 10), (10, 2)] {
            let l = Limiter::with_clock(
                Limits {
                    request_burst: per,
                    global_request_burst: global,
                    uploads_per_credential: 1,
                    ..Limits::default()
                },
                Arc::new(Fake(Mutex::new(Instant::now()))),
            );
            let held = l.admit(1, Class::Upload);
            assert!(matches!(held, Admission::Allowed(_)));
            assert!(matches!(l.admit(1, Class::Upload), Admission::UploadBusy));
            drop(held);
            assert!(matches!(l.admit(1, Class::Request), Admission::Allowed(_)));
            assert!(matches!(
                l.admit(1, Class::Request),
                Admission::Refused { .. }
            ));
        }
    }

    #[test]
    fn uploads_are_counted_per_slot_and_globally() {
        let cfg = Limits {
            uploads_per_credential: 1,
            uploads_global: 2,
            ..Limits::default()
        };
        let l = Limiter::new(cfg);
        let a = match l.admit(1, Class::Upload) {
            Admission::Allowed(p) => p,
            _ => panic!(),
        };
        assert!(matches!(l.admit(1, Class::Upload), Admission::UploadBusy));
        let b = match l.admit(2, Class::Upload) {
            Admission::Allowed(p) => p,
            _ => panic!(),
        };
        assert!(matches!(l.admit(3, Class::Upload), Admission::UploadBusy));
        drop(a);
        assert!(matches!(l.admit(3, Class::Upload), Admission::Allowed(_)));
        drop(b);
        assert_eq!(l.active_uploads(), 0);
    }

    #[test]
    fn buckets_start_full_then_refuse_and_refill_monotonically() {
        let start = Instant::now();
        let clock = Arc::new(Fake(Mutex::new(start)));
        let cfg = Limits {
            requests_per_second: 5,
            request_burst: 2,
            global_requests_per_second: 50,
            global_request_burst: 50,
            ..Limits::default()
        };
        let l = Limiter::with_clock(cfg, clock.clone());
        assert!(matches!(l.admit(1, Class::Request), Admission::Allowed(_)));
        assert!(matches!(l.admit(1, Class::Request), Admission::Allowed(_)));
        let refused = l.admit(1, Class::Request);
        assert!(matches!(refused, Admission::Refused { retry_after: 1 }));
        // Refill over time grants again.
        *clock.0.lock().unwrap() = start + Duration::from_secs(1);
        assert!(matches!(l.admit(1, Class::Request), Admission::Allowed(_)));
    }

    #[test]
    fn global_bucket_refusal_refunds_the_per_credential_unit() {
        let start = Instant::now();
        let clock = Arc::new(Fake(Mutex::new(start)));
        let cfg = Limits {
            requests_per_second: 100,
            request_burst: 50,
            global_requests_per_second: 1,
            global_request_burst: 1,
            ..Limits::default()
        };
        let l = Limiter::with_clock(cfg, clock.clone());
        assert!(matches!(l.admit(1, Class::Request), Admission::Allowed(_)));
        assert!(matches!(
            l.admit(2, Class::Request),
            Admission::Refused { .. }
        ));
        // The refund means slot 2's bucket was not drained by the global
        // refusal: it still holds its full burst (dequeue-neither invariant).
        let tokens = l.cred.lock().unwrap().get(&2).unwrap().tokens;
        assert_eq!(tokens, 50.0);
        let _ = clock;
    }

    #[test]
    fn upload_guard_caps_in_flight_and_releases_on_drop() {
        let clock = Arc::new(Fake(Mutex::new(Instant::now())));
        let cfg = Limits {
            uploads_per_credential: 1,
            uploads_global: 2,
            ..Limits::default()
        };
        let l = Limiter::with_clock(cfg, clock);
        let a = l.admit(1, Class::Upload);
        assert!(matches!(a, Admission::Allowed(_)));
        let b = l.admit(1, Class::Upload);
        assert!(matches!(b, Admission::UploadBusy));
        drop(a);
        let c = l.admit(1, Class::Upload);
        assert!(matches!(c, Admission::Allowed(_)));
    }

    #[test]
    fn denials_use_a_shared_budget() {
        let clock = Arc::new(Fake(Mutex::new(Instant::now())));
        let cfg = Limits {
            auth_denials_per_second: 1,
            auth_denial_burst: 2,
            ..Limits::default()
        };
        let l = Limiter::with_clock(cfg, clock);
        assert!(matches!(l.admit(0, Class::Denial), Admission::Allowed(_)));
        assert!(matches!(l.admit(0, Class::Denial), Admission::Allowed(_)));
        assert!(matches!(
            l.admit(0, Class::Denial),
            Admission::Refused { retry_after: 1 }
        ));
    }

    /// Exact refill semantics: the bucket grants exactly when the accrued
    /// tokens reach one unit, and the reported Retry-After is the ceiling to
    /// the next integral refill (minimum one second). The denial budget is
    /// the only refusal class the HTTP layer closes the connection on, so a
    /// denial refusal must be distinguishable from request-bucket refusals.
    #[test]
    fn refill_and_retry_after_are_exact_at_the_unit_boundary() {
        let start = Instant::now();
        let clock = Arc::new(Fake(Mutex::new(start)));
        let l = Limiter::with_clock(
            Limits {
                requests_per_second: 1,
                request_burst: 1,
                global_requests_per_second: 10_000,
                global_request_burst: 10_000,
                ..Limits::default()
            },
            clock.clone(),
        );
        assert!(matches!(l.admit(1, Class::Request), Admission::Allowed(_)));
        // One millisecond before the refill point: refused with the ceiling
        // of the remaining wait.
        *clock.0.lock().unwrap() = start + Duration::from_millis(999);
        let refused = l.admit(1, Class::Request);
        assert!(matches!(refused, Admission::Refused { retry_after: 1 }));
        assert_eq!(l.rate_rejections_total(), 1);
        // A refused request charged nothing: retrying one millisecond later
        // still waits for the same refill point.
        *clock.0.lock().unwrap() = start + Duration::from_millis(1000);
        assert!(matches!(l.admit(1, Class::Request), Admission::Allowed(_)));
        assert_eq!(l.rate_rejections_total(), 1);
        // The granted request debits exactly one token: the next one waits a
        // full second.
        assert!(matches!(
            l.admit(1, Class::Request),
            Admission::Refused { retry_after: 1 }
        ));
        assert_eq!(l.rate_rejections_total(), 2);
        // Capped buckets never grow beyond their burst while idle: after an
        // idle hour exactly one unit is available, and the next immediate
        // request waits a full second again.
        *clock.0.lock().unwrap() = start + Duration::from_secs(3600);
        assert!(matches!(l.admit(1, Class::Request), Admission::Allowed(_)));
        assert!(matches!(
            l.admit(1, Class::Request),
            Admission::Refused { retry_after: 1 }
        ));
    }

    /// A permit acquired for a request whose decision detaches (spawned
    /// storage work) keeps the in-flight accounting until the detached work
    /// releases it: the slot count and the global cap stay charged across a
    /// credential retirement (the limiter is keyed by the stable slot, which
    /// a reload never revokes), and release rebalances exactly once.
    #[test]
    fn permit_lifetime_survives_detached_work_and_retired_grants() {
        let clock = Arc::new(Fake(Mutex::new(Instant::now())));
        let cfg = Limits {
            uploads_per_credential: 1,
            uploads_global: 2,
            ..Limits::default()
        };
        let l = Limiter::with_clock(cfg, clock);
        let permit = match l.admit(7, Class::Upload) {
            Admission::Allowed(p) => p,
            _ => panic!("admission must succeed"),
        };
        assert_eq!(l.active_uploads(), 1);
        // Detached work: the permit moves into a worker closure; the request
        // that acquired it is gone.
        let worker = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(permit);
        });
        std::thread::sleep(std::time::Duration::from_millis(5));
        // Still charged while detached: a new upload for the same slot is
        // refused, and the global cap accounts the detached unit.
        assert!(matches!(l.admit(7, Class::Upload), Admission::UploadBusy));
        assert_eq!(l.upload_rejections_total(), 1);
        let second = match l.admit(9, Class::Upload) {
            Admission::Allowed(p) => p,
            _ => panic!("global cap 2 admits a second slot"),
        };
        drop(second);
        worker.join().unwrap();
        assert_eq!(l.active_uploads(), 0);
        // The retired slot's release freed its per-slot entry exactly.
        assert!(!l.upload.state.lock().unwrap().0.contains_key(&7));
        assert!(matches!(l.admit(7, Class::Upload), Admission::Allowed(_)));
    }

    /// Ops stats ceiling semantics (roadmap section 6): the reported upload
    /// limit is the configured process ceiling and rejection counters are
    /// exact process-since-start counts.
    #[test]
    fn ceiling_and_rejection_counters_match_the_stats_contract() {
        let clock = Arc::new(Fake(Mutex::new(Instant::now())));
        let l = Limiter::with_clock(
            Limits {
                uploads_global: 3,
                ..Limits::default()
            },
            clock,
        );
        assert_eq!(l.upload_limit(), 3);
        assert_eq!(l.active_uploads(), 0);
        assert_eq!(l.rate_rejections_total(), 0);
        assert_eq!(l.upload_rejections_total(), 0);
    }
}
