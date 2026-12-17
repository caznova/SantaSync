//! Aggregate seal-build inventory budget (storage gate M05).
//!
//! One seal build is bounded per plan — a scratch cap that its spills,
//! merges and manifest all count against, a structural descriptor bound and
//! an enumeration chunk bound. Before this module nothing bounded the *sum*
//! across builds. [`crate::gc::Gc::verify_seal`] deliberately admits
//! overlapping preflights (the exact retry replays the stored status; a lost
//! acknowledgement must be able to rebuild), and the blocking build stage
//! outlives a cancelled HTTP handler: tokio cannot abort a running
//! `spawn_blocking` closure. Without a shared reservation, any number of
//! builds could enumerate at once — unbounded aggregate scratch, descriptors,
//! enumeration RAM and blocking workers — including two live builds of one
//! plan racing each other's scratch directory.
//!
//! The budget is admission arithmetic, not mid-scan enforcement. A build
//! reserves, in one all-or-nothing step under a single critical section:
//!
//! * one worker slot;
//! * scratch: the plan's whole scratch cap (the build already refuses to
//!   exceed it, so the reservation is a hard upper bound on its live runs
//!   and manifest);
//! * descriptors: [`FD_PER_BUILD`], the structural bound asserted by the
//!   `gc_inventory` descriptor-watermark test (FANOUT merge readers plus the
//!   enumeration descriptors);
//! * RAM: the enumeration chunk, one mark page and the stream buffers —
//!   the build's only unshared memory.
//!
//! Live builds therefore cannot exceed the aggregate caps by construction.
//! A refused admission is a typed, retriable refusal that changes nothing:
//! `Busy` when every worker slot is taken, `Quota` when the aggregate
//! scratch/FD/RAM caps leave not enough headroom for the reservation.
//!
//! The reservation is a lease ([`BuildLease`]) that moves into the blocking
//! build closure, so it releases exactly once when the closure completes —
//! after the HTTP handler that admitted it is gone. A handler cancelled
//! while awaiting the build cannot strand unaccounted work, and an aborted
//! not-yet-started job releases with its dropped, never-executed closure.
//! Nothing preallocates: the reservation is arithmetic only.

use std::sync::{Arc, Mutex};

/// Structural per-build descriptor bound: FANOUT merge readers plus the
/// enumeration descriptors (pinned root, shard/leaf listings) — the bound
/// the `gc_inventory` descriptor-watermark test asserts.
pub(crate) const FD_PER_BUILD: usize = crate::gc_inventory::FANOUT + 5;

/// What one admitted build reserves from the aggregate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reservation {
    pub(crate) workers: usize,
    pub(crate) scratch: u64,
    pub(crate) fds: usize,
    pub(crate) mem: u64,
}

/// Aggregate caps across all live builds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InventoryLimits {
    pub(crate) workers: usize,
    pub(crate) scratch_bytes: u64,
    pub(crate) fds: usize,
    pub(crate) mem_bytes: u64,
}

/// Typed refusal. Both leave the plan and the budget untouched and are
/// retriable once live builds release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BudgetFault {
    /// Every worker slot is taken.
    Busy,
    /// The aggregate scratch, descriptor or RAM cap cannot hold one more
    /// reservation.
    Quota,
}

#[derive(Default)]
struct Usage {
    workers: usize,
    scratch: u64,
    fds: usize,
    mem: u64,
}

/// Live reservation sums, for deterministic tests and diagnostics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct UsageSnapshot {
    pub(crate) workers: usize,
    pub(crate) scratch: u64,
    pub(crate) fds: usize,
    pub(crate) mem: u64,
}

/// Process-wide (per GC engine) aggregate inventory budget.
pub(crate) struct InventoryBudget {
    limits: InventoryLimits,
    usage: Mutex<Usage>,
}

impl InventoryBudget {
    pub(crate) fn new(limits: InventoryLimits) -> Self {
        Self {
            limits,
            usage: Mutex::new(Usage::default()),
        }
    }

    /// Admit one build or refuse with a typed fault. Debits every dimension
    /// or none: a partial reservation is never left behind.
    pub(crate) fn try_begin(
        self: &Arc<Self>,
        want: &Reservation,
    ) -> Result<BuildLease, BudgetFault> {
        let mut usage = self.usage.lock().unwrap();
        if usage.workers + want.workers > self.limits.workers {
            return Err(BudgetFault::Busy);
        }
        if usage.scratch.saturating_add(want.scratch) > self.limits.scratch_bytes
            || usage.fds.saturating_add(want.fds) > self.limits.fds
            || usage.mem.saturating_add(want.mem) > self.limits.mem_bytes
        {
            return Err(BudgetFault::Quota);
        }
        usage.workers += want.workers;
        usage.scratch += want.scratch;
        usage.fds += want.fds;
        usage.mem += want.mem;
        Ok(BuildLease {
            budget: Arc::clone(self),
            held: want.clone(),
            on_release: None,
        })
    }

    /// The live reservation sums.
    pub(crate) fn usage(&self) -> UsageSnapshot {
        let usage = self.usage.lock().unwrap();
        UsageSnapshot {
            workers: usage.workers,
            scratch: usage.scratch,
            fds: usage.fds,
            mem: usage.mem,
        }
    }

    /// Release exactly one previously granted reservation. The arithmetic is
    /// exact: a reservation can only be released through its own lease.
    fn release(&self, held: &Reservation) {
        let mut usage = self.usage.lock().unwrap();
        assert!(
            usage.workers >= held.workers
                && usage.scratch >= held.scratch
                && usage.fds >= held.fds
                && usage.mem >= held.mem,
            "budget release would underflow: {held:?} against {:?}",
            self.usage()
        );
        usage.workers -= held.workers;
        usage.scratch -= held.scratch;
        usage.fds -= held.fds;
        usage.mem -= held.mem;
    }
}

/// One admitted build's reservation, released exactly once on drop. The
/// lease moves into the blocking build closure, so it outlives the HTTP
/// handler that admitted it: a cancelled request cannot strand unaccounted
/// work, and tokio dropping a never-executed closure on abort releases the
/// lease without ever running the build.
pub(crate) struct BuildLease {
    budget: Arc<InventoryBudget>,
    held: Reservation,
    on_release: Option<Box<dyn FnOnce() + Send>>,
}

impl BuildLease {
    /// Attach plan bookkeeping (the one-live-build-per-plan slot). It runs
    /// exactly once, before the budget release, whether the lease is dropped
    /// explicitly or by its closure completing or being aborted.
    pub(crate) fn on_release(&mut self, f: Box<dyn FnOnce() + Send>) {
        debug_assert!(self.on_release.is_none(), "one release hook per lease");
        self.on_release = Some(f);
    }
}

impl Drop for BuildLease {
    fn drop(&mut self) {
        if let Some(on_release) = self.on_release.take() {
            on_release();
        }
        self.budget.release(&self.held);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(workers: usize, scratch: u64, fds: usize, mem: u64) -> InventoryLimits {
        InventoryLimits {
            workers,
            scratch_bytes: scratch,
            fds,
            mem_bytes: mem,
        }
    }

    fn reservation(scratch: u64, fds: usize, mem: u64) -> Reservation {
        Reservation {
            workers: 1,
            scratch,
            fds,
            mem,
        }
    }

    #[test]
    fn admission_is_all_or_nothing_and_release_is_exact() {
        let budget = Arc::new(InventoryBudget::new(limits(2, 100, 2 * FD_PER_BUILD, 1000)));
        let small = reservation(40, FD_PER_BUILD, 300);
        let a = budget.try_begin(&small).unwrap();
        let b = budget.try_begin(&small).unwrap();
        // Workers saturated: Busy even though the caps still have room.
        assert!(matches!(budget.try_begin(&small), Err(BudgetFault::Busy)));
        assert_eq!(
            budget.usage(),
            UsageSnapshot {
                workers: 2,
                scratch: 80,
                fds: 2 * FD_PER_BUILD,
                mem: 600,
            }
        );
        // Releasing one lease restores exactly its reservation.
        drop(a);
        assert_eq!(
            budget.usage(),
            UsageSnapshot {
                workers: 1,
                scratch: 40,
                fds: FD_PER_BUILD,
                mem: 300,
            }
        );
        // A free worker slot with a scratch shortfall is Quota, and it
        // leaves nothing behind (all-or-nothing).
        let big = reservation(61, FD_PER_BUILD, 300);
        assert!(matches!(budget.try_begin(&big), Err(BudgetFault::Quota)));
        assert_eq!(
            budget.usage(),
            UsageSnapshot {
                workers: 1,
                scratch: 40,
                fds: FD_PER_BUILD,
                mem: 300,
            }
        );
        // FD and RAM shortfalls are Quota too.
        assert!(matches!(
            budget.try_begin(&reservation(40, 2 * FD_PER_BUILD, 300)),
            Err(BudgetFault::Quota)
        ));
        assert!(matches!(
            budget.try_begin(&reservation(40, FD_PER_BUILD, 1000)),
            Err(BudgetFault::Quota)
        ));
        assert_eq!(
            budget.usage(),
            UsageSnapshot {
                workers: 1,
                scratch: 40,
                fds: FD_PER_BUILD,
                mem: 300,
            }
        );
        // After the last release the budget is exactly empty and admits again.
        drop(b);
        assert_eq!(budget.usage(), UsageSnapshot::default());
        let _c = budget.try_begin(&small).unwrap();
    }

    #[test]
    fn plan_release_hook_runs_once_at_lease_drop() {
        let budget = Arc::new(InventoryBudget::new(limits(1, 10, FD_PER_BUILD, 10)));
        let mut lease = budget
            .try_begin(&reservation(10, FD_PER_BUILD, 10))
            .unwrap();
        let released = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&released);
        lease.on_release(Box::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        assert_eq!(budget.usage().workers, 1);
        drop(lease);
        assert_eq!(released.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(budget.usage(), UsageSnapshot::default());
    }
}
