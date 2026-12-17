//! Constraints on a *whole* locally produced record. Never use this gate to reject
//! an incoming batch: a reader skips individual operations.

use std::{
    collections::{HashMap, HashSet},
    ops::RangeInclusive,
};

use super::{
    Id, InvalidOp, LogRecord, MAX_CONFLICT_ID_ATTEMPTS, MemoryStore, NodeKind, Op, OpOutcome,
    PutNode, ValidatedOp, apply_record, check_kind, remove_matches, replacement_base, validate_op,
};
mod fixed;

/// Only speculative pre-index/seq choices draw on this budget. An ambiguous
/// local batch must not turn sealing into an unbounded hash-preimage search.
struct Search {
    remaining: std::cell::Cell<usize>,
    exhaustive: bool,
}

impl Search {
    fn spend(&self, n: usize) -> bool {
        let before = self.remaining.get();
        self.remaining.set(before.saturating_sub(n));
        before >= n
    }
    fn left(&self) -> bool {
        self.remaining.get() != 0
    }
}

pub(crate) struct RecordFacts<'a> {
    // None: a remove wrote this ID, but its kind and hash are still unknown.
    written: HashMap<Id, Option<&'a PutNode>>,
    seqs: RangeInclusive<u64>,
    has_file_put: bool,
    first_removes: Vec<(Id, u64)>,
    ops: Vec<ValidatedOp<'a>>,
    // For each same-record content change, the only seq that avoids a copy.
    changes: HashMap<Id, Vec<u64>>,
}

impl Default for RecordFacts<'_> {
    fn default() -> Self {
        Self {
            written: HashMap::new(),
            seqs: 1..=u64::MAX,
            has_file_put: false,
            first_removes: Vec::new(),
            ops: Vec::new(),
            changes: HashMap::new(),
        }
    }
}

impl<'a> RecordFacts<'a> {
    pub(crate) fn check(&mut self, op: &'a Op) -> Result<(), InvalidOp> {
        let op = validate_op(op)?;
        match op {
            ValidatedOp::Put { put, id, kind, .. } => {
                let old = self.written.insert(id, Some(put)).flatten();
                check_kind(old.map(PutNode::kind), kind)?;
                if let Some(base) = old.and_then(|p| replacement_base(kind, p.content_hash(), put))
                {
                    self.changes.entry(id).or_default().push(base);
                }
                self.has_file_put |= kind == NodeKind::File;
            }
            ValidatedOp::Remove { id, base_seq } => {
                use std::collections::hash_map::Entry;
                match self.written.entry(id) {
                    Entry::Occupied(_) => {
                        if !remove_matches(base_seq, self.seqs.clone()) {
                            return Err(InvalidOp::RemoveBaseSeq);
                        }
                        self.seqs = base_seq..=base_seq;
                    }
                    Entry::Vacant(v) => {
                        // The matching version must precede this record, unless a
                        // file conflict could have created this ID as a copy.
                        let end = *self.seqs.end();
                        let first = base_seq
                            .checked_add(u64::from(!self.has_file_put))
                            .ok_or(InvalidOp::RemoveBaseSeq)?;
                        if !remove_matches(base_seq, 1..=end) || first > end {
                            return Err(InvalidOp::RemoveBaseSeq);
                        }
                        self.seqs = first.max(*self.seqs.start())..=end;
                        v.insert(None);
                        self.first_removes.push((id, base_seq));
                    }
                }
            }
        }
        self.ops.push(op);
        Ok(())
    }

    fn at_seq(&self, seq: u64, record: &LogRecord, work: &Search) -> Result<(), InvalidOp> {
        if !work.spend(self.ops.len().max(1)) {
            return Err(InvalidOp::ConflictIdTaken);
        }
        let needed: HashSet<_> = self
            .first_removes
            .iter()
            .filter(|(_, base)| *base == seq)
            .map(|(id, _)| *id)
            .collect();
        if needed.is_empty() && self.changes.values().flatten().all(|base| *base == seq) {
            // Ordinary puts plus matching removes: no conflict copy required.
            return Ok(());
        }
        if seq == 1 {
            // Here we actually know the entire initial index.
            for outcome in apply_record(&mut MemoryStore::new(), seq, record)
                .expect("the reducer cannot create a cycle in an empty MemoryStore")
            {
                match outcome {
                    OpOutcome::Invalid(why) => return Err(why),
                    OpOutcome::RemoveIgnored { .. } => return Err(InvalidOp::RemoveBaseSeq),
                    _ => (),
                }
            }
            return Ok(());
        }
        let reserved = self
            .first_removes
            .iter()
            .filter(|(_, base)| *base < seq)
            .map(|(id, _)| *id);
        fixed::Replay::check(seq, &self.ops, &needed, &self.written, reserved, work)
    }

    pub(crate) fn finish(self, record: &LogRecord) -> crate::Result<()> {
        let mut work = Search {
            remaining: std::cell::Cell::new(crate::record::MAX_OPS_PER_RECORD.pow(2)),
            exhaustive: false,
        };
        // Try visible versions and placements across possible append seqs first.
        // Don't search the whole hidden history of one seq before trying the next.
        let result = self.check_sequences(record, &work).or_else(|why| {
            if !work.left() {
                return Err(why);
            }
            work.exhaustive = true;
            self.check_sequences(record, &work)
        });
        result.map_err(|why| {
            if work.left() {
                crate::Error::InvalidOp(why)
            } else {
                crate::Error::Invalid("record: index history search limit reached")
            }
        })
    }

    fn check_sequences(&self, record: &LogRecord, work: &Search) -> Result<(), InvalidOp> {
        if self.seqs.start() == self.seqs.end() {
            return self.at_seq(*self.seqs.start(), record, work);
        }
        // More than 17 content changes on one ID can work only by matching
        // some put's base. That choice must work for the ENTIRE batch.
        if let Some((_, over)) = self
            .changes
            .iter()
            .filter(|(_, v)| v.len() > MAX_CONFLICT_ID_ATTEMPTS)
            .min_by_key(|(id, v)| (v.len(), *id))
        {
            let mut candidates = over.clone();
            candidates.sort_unstable();
            candidates.dedup();
            if !candidates
                .iter()
                .rev()
                .take_while(|_| work.left())
                .any(|s| {
                    self.seqs.contains(s)
                        && self.changes.values().all(|v| {
                            v.iter().filter(|base| *base != s).count() <= MAX_CONFLICT_ID_ATTEMPTS
                        })
                        && self.at_seq(*s, record, work).is_ok()
                })
            {
                return Err(InvalidOp::ConflictIdTaken);
            }
        } else if !self.changes.is_empty()
            && !self
                .seqs
                .clone()
                .rev()
                .take_while(|_| work.left())
                .any(|s| self.at_seq(s, record, work).is_ok())
        {
            // With no overflowing file, disjoint chains suffice. Try a real seq
            // so a narrow range at the end of the log isn't mistaken for fresh IDs.
            return Err(InvalidOp::ConflictIdTaken);
        }
        Ok(())
    }
}
