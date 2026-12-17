//! Cooperative two-tier scheduling. Running units finish; the next unit is
//! selected using the latest focus. No cancellation, progress reset or network
//! permission is implied by a focus change.
use crate::{NodeKind, Result, Vault, browse};
use ssync_format::Id;
use std::collections::VecDeque;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbnailResult {
    pub id: String,
    pub revision: u64,
    pub bytes: Option<Vec<u8>>,
    /// Missing/corrupt thumbnail; distinct from a file with no thumbnail.
    pub failed: bool,
}

pub(crate) const WINDOW: usize = 4;
/// Payload one dispatch window may project when the host names no budget.
pub const WINDOW_BYTES: u64 = 16 * 1024 * 1024;
const THUMBNAIL_CAPACITY: usize = 256;
/// Most stored ciphertext a thumbnail can have. It has no recorded length, so
/// this is the worst-case space claim and the unit of an unobserved window.
pub(crate) const THUMB_STORED: u64 =
    (ssync_format::blob::MAX_THUMB_BYTES + ssync_format::blob::ENVELOPE_OVERHEAD) as u64;
/// Most ids one batch request carries (PROTOCOL §5 fetch-batch).
pub(crate) const MAX_BATCH_FETCH_IDS: usize = ssync_net::MAX_BATCH_FETCH_IDS;
/// Most bytes one batch reply carries, frame headers included.
const MAX_BATCH_FETCH_RESPONSE_BYTES: u64 = ssync_net::MAX_BATCH_FETCH_RESPONSE_BYTES as u64;
/// Per-item frame header of a batch reply (flag, id, length).
const BATCH_FRAME_HEADER: u64 = ssync_net::BATCH_FETCH_FRAME_BYTES as u64;

pub(crate) struct Demand {
    pub id: Id,
    pub displayed: bool,
}

#[derive(Default)]
pub(crate) struct State {
    pub folder: Option<Id>,
    pub generation: u64,
    pub owner: Option<String>,
    pub revision: u64,
    pub thumbnails: VecDeque<Demand>,
    pub pin_fair: Fair,
    pub thumb_fair: Fair,
    /// Largest thumbnail ciphertext this session received; sizes later windows.
    pub thumb_seen: u64,
    /// Whether the server answered a batch fetch this session: `None` until a
    /// reply, `Some(false)` after a refusal of the route. Only a confirmed route
    /// widens a thumbnail window past `WINDOW`, so the per-file fallback stays
    /// bounded.
    pub fetch_batch: Option<bool>,
    pub pin_after: [Id; 2],
    pub pin_lane: std::sync::Arc<std::sync::Mutex<()>>,
    pub thumb_lane: std::sync::Arc<std::sync::Mutex<()>>,
}

/// At most three foreground dispatch windows while background work is ready.
/// Debt survives focus changes, so navigation cannot starve background work.
#[derive(Default)]
pub(crate) struct Fair(u8);
impl Fair {
    pub fn background_due(&self) -> bool {
        self.0 >= 3
    }
    pub fn served(&mut self, foreground: bool) {
        self.0 = if foreground {
            self.0.saturating_add(1).min(3)
        } else {
            0
        };
    }
}
impl State {
    /// Bytes a thumbnail is assumed to occupy in a dispatch window: the largest
    /// seen this session, or the format ceiling until the first batch reply.
    pub(crate) fn thumb_unit(&self) -> u64 {
        if self.thumb_seen == 0 {
            THUMB_STORED
        } else {
            self.thumb_seen
        }
    }
    /// Record a received thumbnail ciphertext length.
    pub(crate) fn observe(&mut self, stored: u64) {
        self.thumb_seen = self.thumb_seen.max(stored);
    }
}

/// Payload one byte-budgeted window may claim: the host budget, never more
/// than one batch reply carries.
pub(crate) fn window_bytes(budget: u64) -> u64 {
    budget.min(MAX_BATCH_FETCH_RESPONSE_BYTES)
}

/// Files one byte-budgeted thumbnail window dispatches: those whose framed
/// replies fit the payload budget (capped at one batch reply) and whose
/// `unit`-byte claims fit the space headroom, never more than a batch request
/// carries. Until `batch` confirms the route, at most `WINDOW`. Any budget
/// dispatches one file; the space claim then decides.
pub(crate) fn window(budget: u64, headroom: u64, unit: u64, batch: Option<bool>) -> usize {
    let unit = unit.max(1);
    let fits = |bytes: u64, per: u64| usize::try_from(bytes / per).unwrap_or(usize::MAX);
    let ids = if batch == Some(true) {
        MAX_BATCH_FETCH_IDS
    } else {
        WINDOW
    };
    fits(window_bytes(budget), unit + BATCH_FRAME_HEADER)
        .min(fits(headroom, unit))
        .max(1)
        .min(ids)
}

pub(crate) fn foreground(db: &rusqlite::Connection, id: Id, folder: Option<Id>) -> Result<bool> {
    let Some(folder) = folder else {
        return Ok(false);
    };
    Ok(db.query_row("WITH RECURSIVE ancestors(id) AS (SELECT ?1 UNION SELECT n.parent FROM nodes n JOIN ancestors a ON n.id=a.id WHERE n.visible=1) SELECT EXISTS(SELECT 1 FROM ancestors WHERE id=?2)", rusqlite::params![id, folder], |r| r.get(0))?)
}

impl Vault {
    /// Last caller wins. Includes descendants of the visible directory. `None`
    /// restores background order. Root is valid; files/invisible IDs are not.
    /// Focus is session-only and is forgotten on lock/reset.
    pub fn set_active_folder(&self, folder: Option<Id>) -> Result<()> {
        let mut g = self.unlocked()?;
        if let Some(id) = folder {
            browse::require(&g.db, &id, NodeKind::Dir)?;
        }
        g.focus.owner = None;
        g.focus.thumbnails.clear();
        if g.focus.folder != folder {
            g.focus.folder = folder;
            g.focus.generation = g.focus.generation.wrapping_add(1);
        }
        Ok(())
    }

    /// Claim a new window. Replaces any prior owner, including its pending thumbnails.
    pub fn begin_focus(&self) -> Result<String> {
        let mut g = self.unlocked()?;
        let owner = hex::encode(ssync_format::random_id()?);
        g.focus.owner = Some(owner.clone());
        g.focus.revision = 0;
        g.focus.folder = None;
        g.focus.thumbnails.clear();
        g.focus.generation = g.focus.generation.wrapping_add(1);
        Ok(owner)
    }

    /// Atomically replace navigation and visible thumbnail demand. Sequence numbers
    /// must increase within the owner lease. Old demand is demoted, not cancelled;
    /// the ready window is capped at 256, evicting oldest background demand first.
    pub fn replace_focus(
        &self,
        owner: String,
        revision: u64,
        folder: Option<Id>,
        thumbnails: Vec<String>,
    ) -> Result<bool> {
        let mut g = self.unlocked()?;
        if g.focus.owner.as_ref() != Some(&owner) || revision <= g.focus.revision {
            return Ok(false);
        }
        if thumbnails.len() > THUMBNAIL_CAPACITY {
            return Err(crate::SsyncError::InvalidArgument(
                "thumbnail window exceeds 256".into(),
            ));
        }
        if let Some(id) = folder {
            browse::require(&g.db, &id, NodeKind::Dir)?;
        }
        let mut ids = VecDeque::new();
        for text in thumbnails {
            let id = browse::parse(&text)?;
            browse::require(&g.db, &id, NodeKind::File)?;
            if !ids.contains(&id) {
                ids.push_back(id);
            }
        }
        // Keep older demotions ahead of newly demoted work. Only explicit demand
        // is foreground again, even when scrolling within the same folder.
        let mut old = std::mem::take(&mut g.focus.thumbnails);
        old.retain(|d| !ids.contains(&d.id));
        let mut background = VecDeque::new();
        for displayed in [false, true] {
            background.extend(
                old.iter()
                    .filter(|d| d.displayed == displayed)
                    .map(|d| Demand {
                        id: d.id,
                        displayed: false,
                    }),
            );
        }
        let overflow = (ids.len() + background.len()).saturating_sub(THUMBNAIL_CAPACITY);
        background.drain(..overflow);
        background.extend(ids.into_iter().map(|id| Demand {
            id,
            displayed: true,
        }));
        g.focus.thumbnails = background;
        g.focus.revision = revision;
        // Viewport-only updates must not preempt the pin or upload drivers.
        if g.focus.folder != folder {
            g.focus.folder = folder;
            g.focus.generation = g.focus.generation.wrapping_add(1);
        }
        Ok(true)
    }

    /// A stale window's teardown cannot clear its replacement's ownership.
    pub fn release_focus(&self, owner: String) -> Result<bool> {
        let mut g = self.unlocked()?;
        if g.focus.owner.as_ref() != Some(&owner) {
            return Ok(false);
        }
        g.focus.owner = None;
        g.focus.folder = None;
        g.focus.thumbnails.clear();
        g.focus.generation = g.focus.generation.wrapping_add(1);
        Ok(true)
    }

    pub fn active_folder(&self) -> Result<Option<Id>> {
        Ok(self.unlocked()?.focus.folder)
    }
}

/// A bounded *ready window*, not a persistent queue. C4 drivers retain durable
/// jobs/progress in SQLCipher and refill this window. The caller supplies current
/// ancestry at each selection, so moves cannot leave stale priority on a job.
/// FIFO within each tier; background gets at least every fourth ready dispatch.
/// Yield an unfinished unit with `push` after saving progress, never cancel it
/// on a focus switch. Policy admission must precede dispatch.
pub struct FocusQueue<T> {
    ready: VecDeque<T>,
    capacity: usize,
    fair: Fair,
}
impl<T> FocusQueue<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            ready: VecDeque::new(),
            capacity,
            fair: Fair::default(),
        }
    }

    /// Returns ownership unchanged if the ready window is full.
    pub fn push(&mut self, job: T) -> std::result::Result<(), T> {
        if self.ready.len() == self.capacity {
            return Err(job);
        }
        self.ready.push_back(job);
        Ok(())
    }

    /// `in_subtree` includes direct children and descendants of `active`.
    /// Blocked admission does not remove or reorder any job.
    pub fn next(
        &mut self,
        active: Option<Id>,
        admitted: bool,
        mut in_subtree: impl FnMut(&T, Id) -> bool,
    ) -> Option<T> {
        if !admitted {
            return None;
        }
        let foreground =
            active.and_then(|folder| self.ready.iter().position(|j| in_subtree(j, folder)));
        let background = self
            .ready
            .iter()
            .position(|j| active.is_none_or(|folder| !in_subtree(j, folder)));
        let index = if self.fair.background_due() {
            background.or(foreground)
        } else {
            foreground.or(background)
        }?;
        let is_foreground = active.is_some_and(|folder| in_subtree(&self.ready[index], folder));
        self.fair.served(is_foreground);
        self.ready.remove(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgeted_window_honours_id_reply_space_and_negotiation_caps() {
        const MIB: u64 = 1 << 20;
        let small = 700;
        assert_eq!(window(16 * MIB, u64::MAX, small, Some(true)), 256);
        assert_eq!(window(u64::MAX, u64::MAX, MIB, Some(true)), 31);
        assert_eq!(window(16 * MIB, u64::MAX, MIB, Some(true)), 15);
        assert_eq!(window(64 * 1024, u64::MAX, small, Some(true)), 88);
        assert_eq!(window(16 * MIB, 10 * small, small, Some(true)), 10);
        assert_eq!(window(1, 0, small, Some(true)), 1);
        for batch in [None, Some(false)] {
            assert_eq!(window(16 * MIB, u64::MAX, small, batch), WINDOW);
            assert_eq!(window(2 * MIB, u64::MAX, MIB, batch), 1);
        }
        assert_eq!(window_bytes(u64::MAX), 32 * MIB);
    }

    #[test]
    fn focus_preempts_at_next_unit_for_every_work_class_without_losing_progress() {
        // Identical selection semantics for pin, thumbnail, upload and export
        // drivers. These are ready-window tests, not C4 persistence tests.
        for class in ["pin", "thumbnail", "upload", "export"] {
            let a = [1; 16];
            let b = [2; 16];
            let mut q = FocusQueue::new(3);
            q.push((a, 0, class)).unwrap();
            q.push((b, 0, class)).unwrap();
            let mut running = q.next(Some(a), true, |j, id| j.0 == id).unwrap();
            running.1 = 42;
            q.push(running).unwrap();
            assert!(q.next(Some(b), false, |j, id| j.0 == id).is_none());
            assert_eq!(
                q.next(Some(b), true, |j, id| j.0 == id).unwrap(),
                (b, 0, class)
            );
            assert_eq!(q.next(None, true, |_, _| false).unwrap(), (a, 42, class));
            assert!(q.next(None, true, |_, _| false).is_none());
        }
    }

    #[test]
    fn continuous_foreground_and_navigation_cannot_starve_ready_background() {
        let mut q = FocusQueue::new(2);
        q.push(false).unwrap();
        q.push(true).unwrap();
        for n in 0..3 {
            assert_eq!(q.next(Some([n; 16]), true, |j, _| *j), Some(true));
            q.push(true).unwrap();
        }
        assert_eq!(q.next(Some([9; 16]), false, |j, _| *j), None);
        assert_eq!(q.next(Some([9; 16]), true, |j, _| *j), Some(false));
    }

    #[test]
    fn bounded_fifo_and_live_ancestry() {
        let mut q = FocusQueue::new(2);
        q.push(1).unwrap();
        q.push(2).unwrap();
        assert_eq!(q.push(3), Err(3));
        assert_eq!(q.next(Some([1; 16]), true, |j, _| *j == 2), Some(2));
        q.push(3).unwrap();
        assert_eq!(q.next(None, true, |_, _| true), Some(1));
        assert_eq!(q.next(None, true, |_, _| true), Some(3));
        assert_eq!(FocusQueue::new(0).push(7), Err(7));
    }
}
