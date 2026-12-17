use std::{
    io,
    path::Path,
    sync::{Arc, Mutex},
};

/// The hard free-space floor every admitted reservation must leave.
pub(crate) const FLOOR: u64 = 256 << 20;

#[derive(Default)]
pub(crate) struct Bodies(Arc<Mutex<Ledger>>);

#[derive(Default)]
struct Ledger {
    bytes: u64,
    inodes: u64,
    records: u64,
    scratch: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct UploadBudget {
    pub body: u64,
    pub stages: u64,
    pub loose: u64,
    pub records: u64,
    pub pack_payload: u64,
}

struct Capacity {
    bytes: u64,
    inodes: u64,
    block: u64,
    /// Some sampled directory sits on a volume that has strictly less than a
    /// tenth of its blocks available to an unprivileged process.
    below_10_pct: bool,
}

pub(crate) struct Reservation {
    ledger: Arc<Mutex<Ledger>>,
    bytes: u64,
    inodes: u64,
    records: u64,
}

#[cfg(test)]
impl Reservation {
    pub(crate) fn reserved_bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut active = self.ledger.lock().unwrap();
        active.bytes -= self.bytes;
        active.inodes -= self.inodes;
        active.records -= self.records;
        if active.records == 0 {
            active.scratch = 0;
        }
    }
}

fn full() -> io::Error {
    io::ErrorKind::StorageFull.into()
}

/// `true` while the blocks available to an unprivileged process are strictly
/// below a tenth of the volume's blocks (`f_bavail * 10 < f_blocks`). Exactly
/// a tenth is admitted, and a filesystem that reports no total blocks is never
/// below it. The `u128` products cannot overflow.
fn below_10_percent(bavail: u64, blocks: u64) -> bool {
    u128::from(bavail) * 10 < u128::from(blocks)
}

impl Capacity {
    fn sample(root: &Path) -> io::Result<Self> {
        let mut result = Self {
            bytes: u64::MAX,
            inodes: u64::MAX,
            block: 1,
            below_10_pct: false,
        };
        for name in ["journal", "blobs", "tmp", "packs"] {
            let s = rustix::fs::statvfs(root.join(name))?;
            result.bytes = result.bytes.min(s.f_bavail.saturating_mul(s.f_frsize));
            // Filesystems without an inode limit can report no inode statistics.
            if s.f_files != 0 {
                result.inodes = result.inodes.min(s.f_favail);
            }
            result.block = result.block.max(s.f_frsize).max(s.f_bsize);
            if below_10_percent(s.f_bavail, s.f_blocks) {
                result.below_10_pct = true;
            }
        }
        Ok(result)
    }
}

pub(crate) fn free(path: &Path) -> io::Result<u64> {
    let s = rustix::fs::statvfs(path)?;
    Ok(s.f_bavail.saturating_mul(s.f_frsize))
}
pub(crate) fn available(journal: &Path, blobs: &Path) -> io::Result<u64> {
    Ok(free(journal)?.min(free(blobs)?))
}

/// One free-space observation: the bytes an unprivileged process can still
/// use, and whether the volume is below its ten-percent share.
struct FreeSample {
    bytes: u64,
    below_10_pct: bool,
}

fn sample_path(path: &Path) -> io::Result<FreeSample> {
    let s = rustix::fs::statvfs(path)?;
    Ok(FreeSample {
        bytes: s.f_bavail.saturating_mul(s.f_frsize),
        below_10_pct: below_10_percent(s.f_bavail, s.f_blocks),
    })
}

fn available_sample(journal: &Path, blobs: &Path) -> io::Result<FreeSample> {
    let j = sample_path(journal)?;
    let b = sample_path(blobs)?;
    Ok(FreeSample {
        bytes: j.bytes.min(b.bytes),
        below_10_pct: j.below_10_pct || b.below_10_pct,
    })
}

/// The ten-percent share as a bare gate, for a store that keeps no
/// `Bodies` ledger: refuse with `StorageFull` while any of `paths` sits on
/// a volume that has strictly less than a tenth of its blocks available.
/// Nothing is charged for it. A path that does not exist yet is skipped;
/// the paths before it decide.
pub(crate) fn refuse_low_volume<'a>(paths: impl IntoIterator<Item = &'a Path>) -> io::Result<()> {
    for path in paths {
        match rustix::fs::statvfs(path) {
            Ok(s) if below_10_percent(s.f_bavail, s.f_blocks) => return Err(full()),
            Ok(_) => {}
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

impl Bodies {
    pub fn reserve(&self, length: u64, write_root: Option<&Path>) -> io::Result<Reservation> {
        self.admit_sample(length, || {
            if let Some(root) = write_root {
                Ok(Some(available_sample(
                    &root.join("journal"),
                    &root.join("blobs"),
                )?))
            } else {
                Ok(None)
            } // reads count toward reservations, but never test the disk
        })
    }
    /// Crate-visible so checkpoint tests can drive deterministic
    /// narrow-headroom admission with a synthetic free-space sample. A
    /// synthetic sample carries no volume share, so only the floor applies.
    #[cfg(test)]
    pub(crate) fn admit(
        &self,
        length: u64,
        free: impl FnOnce() -> io::Result<Option<u64>>,
    ) -> io::Result<Reservation> {
        self.admit_sample(length, || {
            Ok(free()?.map(|bytes| FreeSample {
                bytes,
                below_10_pct: false,
            }))
        })
    }

    fn admit_sample(
        &self,
        length: u64,
        sample: impl FnOnce() -> io::Result<Option<FreeSample>>,
    ) -> io::Result<Reservation> {
        let mut active = self.0.lock().unwrap();
        let total = active.bytes.checked_add(length).ok_or_else(full)?;
        if let Some(s) = sample()? {
            // The volume share is a gate, not a reservation: nothing is
            // charged for it, and a refusal leaves the ledger untouched.
            if s.below_10_pct {
                return Err(full());
            }
            check_bytes(s.bytes, total, active.scratch)?;
        }
        active.bytes = total;
        Ok(self.lease(length, 0, 0))
    }

    pub(crate) fn reserve_upload(
        &self,
        bud: UploadBudget,
        counts: (u64, u64),
        root: &Path,
    ) -> io::Result<Reservation> {
        self.admit_upload(bud, counts, || Capacity::sample(root))
    }

    fn admit_upload(
        &self,
        bud: UploadBudget,
        (locations, segments): (u64, u64),
        sample: impl FnOnce() -> io::Result<Capacity>,
    ) -> io::Result<Reservation> {
        let mut active = self.0.lock().unwrap();
        let Capacity {
            bytes: free,
            inodes: free_inodes,
            block,
            below_10_pct,
        } = sample()?;
        // A low volume is refused before the ledger is touched, so it never
        // holds a lease. The share itself is not reserved.
        if below_10_pct {
            return Err(full());
        }
        let records = active.records.checked_add(bud.records).ok_or_else(full)?;
        // Every prospective record can encounter rotation after other writers.
        let dirs = bud.loose.saturating_mul(2);
        let inodes = bud.stages.saturating_add(dirs).saturating_add(bud.records);
        let total_inodes = active.inodes.checked_add(inodes).ok_or_else(full)?;
        // Stage payload rounding, two staging names, loose directory entries,
        // and packed append framing, block slack and segment names.
        let blocks = bud
            .stages
            .saturating_mul(3)
            .saturating_add(bud.loose.saturating_mul(6))
            .saturating_add(bud.records.saturating_mul(3));
        let bytes = bud
            .body
            .saturating_add(bud.pack_payload)
            .saturating_add(bud.records.saturating_mul(crate::packfile::RECORD_OVERHEAD))
            .saturating_add(blocks.saturating_mul(block));
        let total = active.bytes.checked_add(bytes).ok_or_else(full)?;
        // The single pack writer shares one metadata allowance. Don't shrink it
        // while any pack upload remains: another lease may have grown the index.
        let scratch = if bud.records != 0 {
            active.scratch.max(crate::packfile::metadata_scratch(
                locations.saturating_add(records),
                segments.saturating_add(records),
                block,
            ))
        } else {
            active.scratch
        };
        let scratch_inodes = if records != 0 { 3 } else { 0 };
        if total_inodes.checked_add(scratch_inodes).ok_or_else(full)? > free_inodes {
            return Err(full());
        }
        check_bytes(free, total, scratch)?;
        active.bytes = total;
        active.inodes = total_inodes;
        active.records = records;
        active.scratch = scratch;
        Ok(self.lease(bytes, inodes, bud.records))
    }

    /// Room for one internal pack reclaim: the rewritten live bytes, one new
    /// segment inode and the metadata replacements (ledger, boundary,
    /// index), under the same floor as an upload. The retired segment's
    /// bytes are still counted until its file is unlinked, so nothing is
    /// assumed to be free yet. The ten-percent share does not apply: reclaim
    /// is how a low volume gets room back.
    pub(crate) fn reserve_reclaim(
        &self,
        live_bytes: u64,
        (records, segments): (u64, u64),
        root: &Path,
    ) -> io::Result<Reservation> {
        self.admit_reclaim(live_bytes, (records, segments), || Capacity::sample(root))
    }

    fn admit_reclaim(
        &self,
        live_bytes: u64,
        (records, segments): (u64, u64),
        sample: impl FnOnce() -> io::Result<Capacity>,
    ) -> io::Result<Reservation> {
        let mut active = self.0.lock().unwrap();
        let Capacity {
            bytes: free,
            inodes: free_inodes,
            block,
            below_10_pct: _,
        } = sample()?;
        let total_inodes = active.inodes.checked_add(1).ok_or_else(full)?;
        let bytes =
            live_bytes.saturating_add(crate::packfile::metadata_scratch(records, segments, block));
        let total = active.bytes.checked_add(bytes).ok_or_else(full)?;
        if total_inodes > free_inodes {
            return Err(full());
        }
        check_bytes(free, total, active.scratch)?;
        active.bytes = total;
        active.inodes = total_inodes;
        Ok(self.lease(bytes, 1, 0))
    }

    /// Independent capacity lease for a read-side or repair-side damage mark.
    /// Unlike uploads, a damage mark is allowed to dip below the 256 MiB upload
    /// `FLOOR` and below the ten-percent share, so a disk-full store can still
    /// durably record a damage finding, while charging the shared ledger and
    /// failing closed when the filesystem truly lacks bytes or inodes, or when
    /// what is left is the metadata allowance concurrent pack uploads still hold.
    pub(crate) fn reserve_damage_mark(
        &self,
        bytes: u64,
        inodes: u64,
        root: &Path,
    ) -> io::Result<Reservation> {
        self.admit_damage_mark(bytes, inodes, || Capacity::sample(root))
    }

    fn admit_damage_mark(
        &self,
        bytes: u64,
        inodes: u64,
        sample: impl FnOnce() -> io::Result<Capacity>,
    ) -> io::Result<Reservation> {
        let mut active = self.0.lock().unwrap();
        let Capacity {
            bytes: free,
            inodes: free_inodes,
            block,
            below_10_pct: _,
        } = sample()?;
        let needed = bytes.saturating_add(block.saturating_mul(2));
        let total = active.bytes.checked_add(needed).ok_or_else(full)?;
        let total_inodes = active.inodes.checked_add(inodes).ok_or_else(full)?;
        // Below the upload floor, but never into the metadata allowance a
        // concurrent pack upload still holds for its own boundary, index and
        // ledger replacements: a mark that spent it could leave an
        // acknowledged record's fence without room to publish.
        let (scratch, scratch_inodes) = if active.records != 0 {
            (active.scratch, 3)
        } else {
            (0, 0)
        };
        if total.checked_add(scratch).is_none_or(|n| n > free)
            || total_inodes + scratch_inodes > free_inodes
        {
            return Err(full());
        }
        active.bytes = total;
        active.inodes = total_inodes;
        Ok(self.lease(needed, inodes, 0))
    }

    #[cfg(test)]
    pub fn has_upload_reservations(&self) -> bool {
        self.0.lock().unwrap().inodes != 0
    }

    /// Drives one reclaim admission against a synthetic sample: `ample`
    /// room, or a disk whose free bytes sit below the floor.
    #[cfg(test)]
    pub(crate) fn admit_reclaim_for_test(
        &self,
        live_bytes: u64,
        counts: (u64, u64),
        ample: bool,
    ) -> io::Result<Reservation> {
        self.admit_reclaim(live_bytes, counts, || {
            Ok(Capacity {
                bytes: if ample { u64::MAX / 2 } else { 0 },
                inodes: u64::MAX,
                block: 1,
                below_10_pct: false,
            })
        })
    }

    fn lease(&self, bytes: u64, inodes: u64, records: u64) -> Reservation {
        Reservation {
            ledger: self.0.clone(),
            bytes,
            inodes,
            records,
        }
    }
}

fn check_bytes(free: u64, bytes: u64, scratch: u64) -> io::Result<()> {
    if free
        .checked_sub(bytes)
        .and_then(|n| n.checked_sub(scratch))
        .is_none_or(|n| n < FLOOR)
    {
        Err(full())
    } else {
        Ok(())
    }
}

#[test]
fn cancellation_refusal_and_completion_release_only_their_reservation() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };
    let bodies = Bodies::default();
    let admit = |n| bodies.admit(n, || Ok(Some(FLOOR + 123)));
    let read = bodies.reserve(23, None).unwrap();
    let mut stalled = Box::pin(async {
        let _lease = admit(100).unwrap();
        std::future::pending::<()>().await
    });
    assert_eq!(
        stalled
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop())),
        Poll::Pending
    );
    assert_eq!(admit(1).err().unwrap().kind(), io::ErrorKind::StorageFull);
    drop(stalled);
    assert!(admit(101).is_err());
    drop(admit(100).unwrap());
    drop(read);
    drop(admit(123).unwrap());
    assert_eq!(bodies.0.lock().unwrap().bytes, 0);
}

#[test]
fn packed_admission_counts_stage_growth_replacement_metadata_and_inodes() {
    let bodies = Bodies::default();
    let block = 4096;
    let bud = UploadBudget {
        body: 4097,
        stages: 1,
        loose: 0,
        records: 1,
        pack_payload: 4097,
    };
    let counts = (4_000_000, 24);
    let peak = FLOOR
        + 2 * bud.body
        + crate::packfile::RECORD_OVERHEAD
        + 6 * block
        + crate::packfile::metadata_scratch(counts.0 + 1, counts.1 + 1, block);
    let admit = |bytes, inodes| {
        bodies.admit_upload(bud, counts, || {
            Ok(Capacity {
                bytes,
                inodes,
                block,
                below_10_pct: false,
            })
        })
    };
    assert_eq!(
        admit(peak - 1, 5).err().unwrap().kind(),
        io::ErrorKind::StorageFull
    );
    assert_eq!(
        admit(peak, 4).err().unwrap().kind(),
        io::ErrorKind::StorageFull
    );
    let held = admit(peak, 5).unwrap();
    assert!(admit(peak, 5).is_err());
    assert!(bodies.admit(1, || Ok(Some(peak))).is_err());
    drop(held);
    assert!(admit(peak, 5).is_ok());
    let active = bodies.0.lock().unwrap();
    assert_eq!(
        (active.bytes, active.inodes, active.records, active.scratch),
        (0, 0, 0, 0)
    );
}

#[test]
fn concurrent_uploads_keep_grown_scratch_and_failed_admission_is_atomic() {
    let bodies = Bodies::default();
    let packed = UploadBudget {
        body: 101,
        stages: 1,
        loose: 0,
        records: 1,
        pack_payload: 101,
    };
    let loose = UploadBudget {
        body: 65_536,
        stages: 1,
        loose: 1,
        records: 0,
        pack_payload: 0,
    };
    let ample = || {
        Ok(Capacity {
            bytes: FLOOR * 4,
            inodes: 10,
            block: 4096,
            below_10_pct: false,
        })
    };
    let first = bodies.admit_upload(packed, (0, 0), ample).unwrap();
    let original = bodies.0.lock().unwrap().scratch;
    let second = bodies.admit_upload(packed, (0, 0), ample).unwrap();
    assert!(
        bodies
            .admit_upload(loose, (0, 0), || Ok(Capacity {
                inodes: 9,
                ..ample()?
            }))
            .is_err()
    );
    assert!(bodies.admit_upload(loose, (0, 0), ample).is_ok());
    assert_eq!(
        bodies
            .admit_upload(packed, (10_000, 200), || Err(
                io::ErrorKind::QuotaExceeded.into()
            ))
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::QuotaExceeded
    );
    let grown = bodies.0.lock().unwrap().scratch;
    assert!(grown > original);
    drop(second);
    assert_eq!(bodies.0.lock().unwrap().scratch, grown);
    drop(first);
    assert_eq!(bodies.0.lock().unwrap().scratch, 0);
}

#[test]
fn checkpoint_peak_rejects_narrow_headroom() {
    let bodies = Bodies::default();
    let length = 1024 * 1024;
    let peak = crate::checkpoint::peak_allocation(length).unwrap();
    let free = FLOOR + length + 1024;
    assert!(bodies.admit(length, || Ok(Some(free))).is_ok());
    assert_eq!(
        bodies.admit(peak, || Ok(Some(free))).err().unwrap().kind(),
        io::ErrorKind::StorageFull
    );
    assert!(bodies.admit(peak, || Ok(Some(FLOOR + peak))).is_ok());
    assert!(crate::checkpoint::peak_allocation(u64::MAX).is_err());
}

/// Disk-warning telemetry is never admission data: with the watermark in any
/// state (ok, low, unknown, disabled) the hard 256 MiB floor refuses exactly
/// the same writes. The watermark only observes; it is not consulted by the
/// reservation path, so a low cached sample cannot wave a write through and
/// an unknown sample cannot turn a healthy vault away.
#[test]
fn watermark_states_never_substitute_for_the_hard_floor() {
    use crate::watermark::{Snapshot, State};
    let snap = |state: State, available: Option<u64>| Snapshot {
        state,
        available,
        age_s: Some(3),
        threshold: 1 << 30,
        transition_from: None,
        reminder: false,
    };
    let bodies = Bodies::default();
    // Free space just above the floor plus this body: admitted for every
    // warning state, including low and unknown samples.
    let free = FLOOR + 100;
    for warning in [
        snap(State::Ok, Some(free)),
        snap(State::Low, Some(FLOOR - 7)),
        snap(State::Unknown, None),
        snap(State::Disabled, None),
    ] {
        let _ = warning; // telemetry only: never passed to admit
        assert!(bodies.admit(99, || Ok(Some(free))).is_ok());
    }
    // Below the floor after reservations: refused for every warning state.
    let free = FLOOR + 50;
    for warning in [
        snap(State::Ok, Some(free)),
        snap(State::Low, Some(FLOOR - 7)),
        snap(State::Unknown, None),
    ] {
        let _ = warning;
        assert!(bodies.admit(51, || Ok(Some(free))).is_err());
    }
}

#[test]
fn damage_mark_lease_dips_below_upload_floor_and_fails_at_zero() {
    let bodies = Bodies::default();
    let block = 4096;
    // Below the 256 MiB upload floor: uploads are refused, but a damage mark
    // with room for its bytes + slack is admitted and releases on drop.
    let low_free = FLOOR / 2;
    let packed = UploadBudget {
        body: 100,
        stages: 1,
        loose: 0,
        records: 1,
        pack_payload: 100,
    };
    assert_eq!(
        bodies
            .admit_upload(packed, (0, 0), || Ok(Capacity {
                bytes: low_free,
                inodes: 100,
                block,
                below_10_pct: false,
            }))
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::StorageFull
    );
    let lease = bodies
        .admit_damage_mark(256, 0, || {
            Ok(Capacity {
                bytes: low_free,
                inodes: 0,
                block,
                below_10_pct: false,
            })
        })
        .unwrap();
    assert_eq!(lease.reserved_bytes(), 256 + 2 * block);
    // Truly out of bytes or out of inodes when a rewrite needs an inode: fail closed.
    assert_eq!(
        bodies
            .admit_damage_mark(256, 0, || Ok(Capacity {
                bytes: 256 + 2 * block,
                inodes: 0,
                block,
                below_10_pct: false,
            }))
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::StorageFull
    );
    assert_eq!(
        bodies
            .admit_damage_mark(256, 1, || Ok(Capacity {
                bytes: low_free,
                inodes: 0,
                block,
                below_10_pct: false,
            }))
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::StorageFull
    );
    drop(lease);
    let active = bodies.0.lock().unwrap();
    assert_eq!((active.bytes, active.inodes), (0, 0));
}

/// Gate 9 SHOULDFIX-3: while a pack upload is in flight its metadata
/// allowance (boundary, index and ledger replacements, three inodes) is
/// reserved for its fence. A damage mark may dip below the upload floor but
/// not into that allowance, so the acknowledged record can always publish.
#[test]
fn damage_mark_never_spends_the_metadata_allowance_of_concurrent_uploads() {
    let bodies = Bodies::default();
    let block = 4096;
    let packed = UploadBudget {
        body: 100,
        stages: 1,
        loose: 0,
        records: 1,
        pack_payload: 100,
    };
    let upload = bodies
        .admit_upload(packed, (1_000_000, 8), || {
            Ok(Capacity {
                bytes: FLOOR * 4,
                inodes: 10,
                block,
                below_10_pct: false,
            })
        })
        .unwrap();
    let scratch = bodies.0.lock().unwrap().scratch;
    assert!(scratch > 0);
    let held = bodies.0.lock().unwrap().bytes;
    // The disk has room for the mark's own bytes and slack, but only the
    // upload's metadata allowance beyond that: refused.
    let mark_bytes = 256 + 2 * block;
    let tight = |extra: u64, inodes: u64| {
        bodies.admit_damage_mark(256, inodes, || {
            Ok(Capacity {
                bytes: held + mark_bytes + extra,
                inodes: u64::MAX,
                block,
                below_10_pct: false,
            })
        })
    };
    assert_eq!(
        tight(0, 0).err().unwrap().kind(),
        io::ErrorKind::StorageFull
    );
    assert_eq!(
        tight(scratch - 1, 0).err().unwrap().kind(),
        io::ErrorKind::StorageFull
    );
    let lease = tight(scratch, 0).unwrap();
    drop(lease);
    drop(upload);
    // Without a concurrent upload there is no allowance to keep.
    let free = bodies.0.lock().unwrap().bytes;
    assert!(
        bodies
            .admit_damage_mark(256, 0, || {
                Ok(Capacity {
                    bytes: free + mark_bytes,
                    inodes: u64::MAX,
                    block,
                    below_10_pct: false,
                })
            })
            .is_ok()
    );
    // The inode side of the same allowance.
    let upload = bodies
        .admit_upload(packed, (1_000_000, 8), || {
            Ok(Capacity {
                bytes: FLOOR * 4,
                inodes: u64::MAX,
                block,
                below_10_pct: false,
            })
        })
        .unwrap();
    let held_inodes = bodies.0.lock().unwrap().inodes;
    let rewrite = |free_inodes: u64| {
        bodies.admit_damage_mark(256, 1, || {
            Ok(Capacity {
                bytes: FLOOR * 4,
                inodes: free_inodes,
                block,
                below_10_pct: false,
            })
        })
    };
    assert_eq!(
        rewrite(held_inodes + 3).err().unwrap().kind(),
        io::ErrorKind::StorageFull
    );
    drop(rewrite(held_inodes + 4).unwrap());
    drop(upload);
    let active = bodies.0.lock().unwrap();
    assert_eq!(
        (active.bytes, active.inodes, active.records, active.scratch),
        (0, 0, 0, 0)
    );
}
