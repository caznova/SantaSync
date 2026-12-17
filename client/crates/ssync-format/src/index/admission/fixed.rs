//! Feasibility at a sequence forced by the batch. Only facts used to *drop* an op
//! matter here: a parent repair, for example, has no effect on later admission.
use std::collections::{HashMap, HashSet};

use super::super::{
    Id, InvalidOp, NodeKind, PutNode, ValidatedOp, conflict_candidates, needs_copy, remove_matches,
};

#[derive(Clone, Copy)]
enum Slot<'a> {
    Prior,          // only its existence in the prior index is required
    Written,        // written at the append seq; no file hash established
    File(&'a [u8]), // explicit put or implicit conflict copy, at the append seq
}

#[derive(Default)]
struct State<'a> {
    slots: HashMap<Id, Slot<'a>>,
    undo: Vec<(Id, Option<Slot<'a>>)>,
    prior_left: u64,
}

impl<'a> State<'a> {
    fn write(&mut self, id: Id, slot: Slot<'a>) {
        self.undo.push((id, self.slots.insert(id, slot)));
    }
    // Charge a previously unaccounted-for ID exactly once, even if this record
    // later overwrites it. Undo refunds only the original insertion.
    fn occupy_prior(&mut self, id: Id) -> bool {
        debug_assert!(!self.slots.contains_key(&id));
        if self.prior_left == 0 {
            return false;
        }
        self.prior_left -= 1;
        self.write(id, Slot::Prior);
        true
    }
    fn restore(&mut self, mark: usize) {
        for (id, old) in self.undo.drain(mark..).rev() {
            if let Some(slot) = old {
                self.slots.insert(id, slot);
            } else if matches!(self.slots.remove(&id), Some(Slot::Prior)) {
                self.prior_left += 1;
            }
        }
    }
}

pub(super) struct Replay<'a> {
    seq: u64,
    ops: &'a [ValidatedOp<'a>],
    // These targets must start vacant and be filled by distinct earlier copies.
    needed: &'a HashSet<Id>,
    explicit: &'a HashMap<Id, Option<&'a PutNode>>,
    // Named slots and overlaps at the append seq are promising places to put
    // a copy. Only the hints pass prunes other choices: older chains can overlap too.
    significant: HashSet<Id>,
    hashes: Vec<&'a [u8]>,
    later_conflicts: Vec<usize>,
    hints: Vec<u64>,
    work: &'a super::Search,
}

impl<'a> Replay<'a> {
    pub(super) fn check(
        seq: u64,
        ops: &'a [ValidatedOp<'a>],
        needed: &'a HashSet<Id>,
        explicit: &'a HashMap<Id, Option<&'a PutNode>>,
        reserved: impl Iterator<Item = Id>,
        work: &'a super::Search,
    ) -> Result<(), InvalidOp> {
        let mut later_conflicts = vec![0; ops.len()];
        let mut next = HashMap::<Id, (&PutNode, usize)>::new();
        for (i, op) in ops.iter().enumerate().rev() {
            if let ValidatedOp::Put { id, put, kind, .. } = *op {
                let count = next.get(&id).map_or(0, |&(later, count)| {
                    count + usize::from(needs_copy(kind, put.content_hash(), seq, later))
                });
                later_conflicts[i] = count;
                next.insert(id, (put, count));
            }
        }
        let mut significant: HashSet<_> = explicit.keys().copied().collect();
        let mut chains = HashSet::new();
        let mut slots = HashSet::new();
        // [] stands for a historical hash unequal to every (validated 32-byte)
        // hash in the batch. No file info, key or manifest is cloned.
        let mut hashes = HashSet::from([&[][..]]);
        for op in ops {
            if let ValidatedOp::Put { id, put, .. } = op
                && let Some(file) = &put.file
            {
                hashes.insert(file.content_hash.as_slice());
                if chains.insert(*id) {
                    for c in conflict_candidates(*id, seq) {
                        if !slots.insert(c) {
                            significant.insert(c);
                        }
                    }
                }
            }
        }
        let mut hints = vec![1, seq - 1];
        hints.extend(
            ops.iter()
                .map(|op| match op {
                    ValidatedOp::Put { put, .. } => put.base_seq,
                    ValidatedOp::Remove { base_seq, .. } => *base_seq,
                })
                .filter(|s| (1..seq).contains(s)),
        );
        hints.sort_unstable();
        hints.dedup();
        let mut hashes: Vec<_> = hashes.into_iter().collect();
        hashes.sort_unstable();
        let mut state = State {
            // A conflict creates only its copy; it replaces its source. Thus
            // every prior ID needs one op in some strictly earlier record.
            prior_left: (seq - 1).saturating_mul(crate::record::MAX_OPS_PER_RECORD as u64),
            ..State::default()
        };
        for id in reserved {
            if !state.occupy_prior(id) {
                return Err(InvalidOp::RemoveBaseSeq);
            }
        }
        let replay = Self {
            seq,
            ops,
            needed,
            explicit,
            significant,
            hashes,
            later_conflicts,
            hints,
            work,
        };
        if replay.walk(0, &mut state) {
            Ok(())
        } else if needed.is_empty() {
            Err(InvalidOp::ConflictIdTaken)
        } else {
            Err(InvalidOp::RemoveBaseSeq)
        }
    }

    fn walk(&self, start: usize, state: &mut State<'a>) -> bool {
        for (i, op) in self.ops.iter().enumerate().skip(start) {
            if !self.work.spend(1) {
                return false;
            }
            match *op {
                ValidatedOp::Remove { id, base_seq } => match state.slots.get(&id) {
                    Some(Slot::Written | Slot::File(_)) => {
                        if !remove_matches(base_seq, self.seq..=self.seq) {
                            return false;
                        }
                    }
                    _ => {
                        if !remove_matches(base_seq, 1..=self.seq - 1) {
                            return false;
                        }
                        state.write(id, Slot::Written);
                    }
                },
                ValidatedOp::Put { id, put, kind, .. } => {
                    let Some(file) = &put.file else {
                        // try_chain never assigns a file copy to an explicit directory.
                        state.write(id, Slot::Written);
                        continue;
                    };
                    let incoming = Slot::File(&file.content_hash);
                    let old = state.slots.get(&id).copied();
                    let hash = match old {
                        Some(Slot::File(hash)) => Some(hash),
                        _ => None,
                    };
                    let prior = matches!(old, None | Some(Slot::Prior));
                    let must_copy = hash.is_some() && needs_copy(kind, hash, self.seq, put);
                    // Prefer no extra copies. On the exhaustive pass occupancy
                    // can matter even if no remove names the copy itself.
                    let seek_copy = hash.is_none()
                        && (prior || put.base_seq != self.seq)
                        && (self.work.exhaustive
                            || self.needed.iter().any(|id| !state.slots.contains_key(id)));
                    if !must_copy && !seek_copy {
                        state.write(id, incoming);
                        continue;
                    }
                    if !must_copy {
                        let mark = state.undo.len();
                        state.write(id, incoming);
                        if self.walk(i + 1, state) {
                            return true;
                        }
                        state.restore(mark);
                    }
                    if prior {
                        if old.is_none() && !state.occupy_prior(id) {
                            return false;
                        }
                        // Only an actual derivation can witness an implicit target.
                        // Try versions named in the batch before other legal seqs.
                        return self
                            .hints
                            .iter()
                            .copied()
                            .chain(
                                (1..if self.work.exhaustive { self.seq } else { 1 })
                                    .filter(|s| self.hints.binary_search(s).is_err()),
                            )
                            .take_while(|_| self.work.left())
                            .filter(|s| *s != put.base_seq)
                            .any(|s| self.try_chain(i, id, put, s, hash, state));
                    }
                    return self.try_chain(i, id, put, self.seq, hash, state);
                }
            }
        }
        true
    }

    fn try_chain(
        &self,
        i: usize,
        id: Id,
        put: &'a PutNode,
        version: u64,
        hash: Option<&'a [u8]>,
        state: &mut State<'a>,
    ) -> bool {
        let mark = state.undo.len();
        let free = |c: &Id| *c != id && !state.slots.contains_key(c);
        if !self.work.spend(super::MAX_CONFLICT_ID_ATTEMPTS) {
            return false;
        }
        let candidates: Vec<_> = conflict_candidates(id, version).filter(free).collect();
        // Slots beyond this point are needed by later definite changes to the
        // same file. Choosing one now would skip (consume) too many candidates.
        let leave = if version == self.seq {
            self.later_conflicts[i]
        } else {
            0
        };
        let choices = candidates.len().saturating_sub(leave);
        let incoming_hash = put.file.as_ref().unwrap().content_hash.as_slice();
        let mut tried_unreferenced = false;
        for c in candidates.into_iter().take(choices) {
            let significant = self.significant.contains(&c);
            let promising = significant || (hash.is_some() && !tried_unreferenced);
            // A future directory cannot receive a file copy. It need not
            // already exist unless we actually skip it to reach a later ID.
            let target_put = self.explicit.get(&c).copied().flatten();
            if (self.work.exhaustive || promising)
                && target_put.is_none_or(|p| p.kind() != NodeKind::Dir)
            {
                let choices: &[&[u8]] = match (&hash, target_put) {
                    (Some(h), _) => std::slice::from_ref(h),
                    (None, Some(_)) => &self.hashes,
                    // Without a put to this ID only its occupancy can matter.
                    (None, None) => &[&[]],
                };
                for &old_hash in choices {
                    if !self.work.spend(1) {
                        state.restore(mark);
                        return false;
                    }
                    if !needs_copy(NodeKind::File, Some(old_hash), version, put) {
                        continue;
                    }
                    let branch = state.undo.len();
                    state.write(c, Slot::File(old_hash));
                    state.write(id, Slot::File(incoming_hash));
                    if self.walk(i + 1, state) {
                        return true;
                    }
                    state.restore(branch);
                }
            }
            tried_unreferenced = !significant;
            // A prior occupant would send the reader to the next candidate.
            if self.needed.contains(&c) || !state.occupy_prior(c) {
                break;
            }
        }
        state.restore(mark);
        false
    }
}
