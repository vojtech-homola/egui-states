//! The latest changes of a state, so that a viewer which has an earlier
//! version gets what changed instead of the whole state.
//!
//! A log lives in the storage of its state and is used under the storage
//! lock, which gives it the order of the changes. It is an optimization only:
//! a viewer that cannot follow it is served from the storage itself.

use std::collections::VecDeque;

use bytes::Bytes;

use crate::server_core::passive::Mirror;

/// The most bytes the log of one state may keep.
const MAX_BYTES: usize = 64 << 20;

/// The most entries a log may keep. It bounds the time a viewer takes to go
/// through them and the time it takes to free them.
const MAX_ENTRIES: usize = 1 << 16;

/// Roughly what an entry takes besides its values, and what each value takes
/// besides its content: its shared header and the overhead of the allocator.
const ENTRY_BYTES: usize = 80;
const VALUE_BYTES: usize = 48;

/// The changed keys a log may keep however few keys are left.
const MIN_KEYS: usize = 64;

/// A change as a log keeps it.
pub(crate) trait Change {
    /// What the entry takes of the limit of its log.
    fn cost(&self) -> usize;

    /// Whether a viewer needs only this change and not `previous`, the one
    /// right before it.
    fn replaces(&self, previous: &Self) -> bool;
}

/// The key of a keyed state that changed. The limit counts keys.
impl Change for u32 {
    fn cost(&self) -> usize {
        1
    }

    fn replaces(&self, previous: &Self) -> bool {
        self == previous
    }
}

/// The cost of an entry that keeps `values` alive.
pub(crate) fn entry_cost(values: &[&Bytes]) -> usize {
    let values = values.iter().map(|value| VALUE_BYTES + value.len());
    ENTRY_BYTES + values.sum::<usize>()
}

/// The limit for the log of a collection with `len` items of `bytes` in all.
/// A viewer that missed changes of about four times the collection does better
/// with the collection itself.
pub(crate) fn collection_limit(bytes: usize, len: usize) -> usize {
    len.saturating_mul(16)
        .saturating_add(bytes)
        .saturating_mul(4)
        .min(MAX_BYTES)
}

pub(crate) struct Log<T> {
    /// The latest version with a change that is not in the log. A viewer can
    /// follow the log from this version on.
    floor: u64,
    /// Changes with their versions, in order.
    entries: VecDeque<(u64, T)>,
    cost: usize,
}

impl<T> Default for Log<T> {
    fn default() -> Self {
        Self {
            floor: 0,
            entries: VecDeque::new(),
            cost: 0,
        }
    }
}

impl<T: Change> Log<T> {
    /// Drops the log at version `seq`, which may have changed in a way the log
    /// does not tell. A viewer with an earlier version cannot follow it.
    pub(crate) fn clear(&mut self, seq: u64) {
        self.floor = seq;
        if self.entries.capacity() != 0 {
            drop(self.retire(seq));
        }
    }

    /// Like [`Self::clear`], and returns what was in the log, so that it can
    /// be freed without the storage lock.
    pub(crate) fn retire(&mut self, seq: u64) -> Self {
        let empty = Self {
            floor: seq,
            ..Self::default()
        };
        std::mem::replace(self, empty)
    }

    /// Adds a change of version `seq`. The oldest ones make room for it.
    pub(crate) fn push(&mut self, seq: u64, change: T, limit: usize) {
        if let Some((_, last)) = self.entries.back()
            && change.replaces(last)
        {
            self.cost -= last.cost();
            self.entries.pop_back();
        }
        let cost = change.cost();
        while (self.cost + cost > limit || self.entries.len() >= MAX_ENTRIES)
            && let Some((seq, oldest)) = self.entries.pop_front()
        {
            self.cost -= oldest.cost();
            self.floor = seq;
        }
        if cost > limit {
            self.floor = seq;
        } else {
            self.cost += cost;
            self.entries.push_back((seq, change));
        }
        // The limit follows a collection that gets smaller, and so does this.
        let (len, capacity) = (self.entries.len(), self.entries.capacity());
        if capacity > 256 && capacity > 4 * len {
            self.entries.shrink_to(2 * len);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// The changes since version `seq` of a viewer, `None` when it cannot
    /// follow the log. A viewer without any version, which is 0, never can.
    pub(crate) fn after(&self, seq: u64) -> Option<impl Iterator<Item = &T>> {
        (seq != 0 && seq >= self.floor).then(|| {
            let start = self.entries.partition_point(|entry| entry.0 <= seq);
            self.entries.range(start..).map(|entry| &entry.1)
        })
    }
}

impl Log<u32> {
    /// Notes that `key` of a state with `live` keys changed from the version
    /// `previous`, 0 for a new or removed one, to `seq`, which is 0 without a
    /// mirror. With more changes than keys, comparing all of them is cheaper.
    pub(crate) fn key_changed(
        &mut self,
        mirror: &Mirror,
        key: u32,
        previous: u64,
        seq: u64,
        live: usize,
    ) {
        if seq == 0 {
            return;
        }
        // Without viewers the version may stay the same from now on, and yet
        // the log may still be full: see `PassiveSync::release`.
        if !mirror.wants_encoding() {
            self.clear(seq);
        } else if seq != previous {
            self.push(seq, key, live.max(MIN_KEYS));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(log: &Log<u32>, seq: u64) -> Option<Vec<u32>> {
        log.after(seq).map(|keys| keys.copied().collect())
    }

    #[test]
    fn a_log_serves_only_viewers_that_missed_nothing_else() {
        let mut log = Log::default();
        assert_eq!(after(&log, 0), None, "a new viewer has nothing yet");
        log.clear(4);
        for (seq, key) in [(5, 1), (5, 2), (6, 3)] {
            log.push(seq, key, 10);
        }
        assert_eq!(after(&log, 3), None);
        assert_eq!(after(&log, 4), Some(vec![1, 2, 3]));
        assert_eq!(after(&log, 5), Some(vec![3]));
        assert_eq!(after(&log, 6), Some(vec![]));
        log.clear(7);
        assert_eq!(after(&log, 6), None);
        assert_eq!(after(&log, 7), Some(vec![]));
        assert_eq!(log.cost, 0);
    }

    #[test]
    fn the_oldest_changes_go_first_and_raise_the_floor() {
        let mut log = Log::default();
        log.clear(1);
        for seq in 2..=9 {
            log.push(seq, seq as u32, 3);
        }
        assert_eq!(log.cost, 3);
        assert_eq!(after(&log, 5), None);
        assert_eq!(after(&log, 6), Some(vec![7, 8, 9]));
        // A change over the limit by itself leaves nothing to follow.
        log.push(10, 10, 0);
        assert_eq!(after(&log, 9), None);
        assert_eq!(after(&log, 10), Some(vec![]));
    }

    #[test]
    fn a_repeated_change_takes_the_place_of_the_last_one() {
        let mut log = Log::default();
        log.clear(1);
        for seq in 2..100 {
            log.push(seq, 7, 2);
        }
        assert_eq!(log.cost, 1);
        // No matter which of them the viewer has.
        assert_eq!(after(&log, 1), Some(vec![7]));
        assert_eq!(after(&log, 98), Some(vec![7]));
        assert_eq!(after(&log, 99), Some(vec![]));
    }

    #[test]
    fn the_limit_follows_the_collection_up_to_a_maximum() {
        assert_eq!(collection_limit(1000, 10), 4640);
        assert_eq!(collection_limit(MAX_BYTES, 1), MAX_BYTES);
        assert_eq!(collection_limit(usize::MAX, usize::MAX), MAX_BYTES);
        let value = Bytes::from_static(&[0; 10]);
        let expected = ENTRY_BYTES + 2 * (VALUE_BYTES + 10);
        assert_eq!(entry_cost(&[&value, &value]), expected);
    }

    #[test]
    fn a_log_never_holds_more_than_the_most_entries() {
        let mut log = Log::default();
        log.clear(1);
        let last = 2 * MAX_ENTRIES as u64;
        for seq in 2..=last {
            log.push(seq, seq as u32, usize::MAX);
            assert!(log.entries.len() <= MAX_ENTRIES);
        }
        // Not even for a moment, which would double what it allocates.
        assert_eq!(log.entries.capacity(), MAX_ENTRIES);
        assert_eq!(log.cost, MAX_ENTRIES);
        let first = last - MAX_ENTRIES as u64;
        assert!(after(&log, first - 1).is_none());
        assert_eq!(after(&log, first).unwrap().len(), MAX_ENTRIES);
    }

    #[test]
    fn a_log_with_a_lower_limit_gives_its_memory_back() {
        let mut log = Log::default();
        for seq in 1..=10_000 {
            log.push(seq, seq as u32, 10_000);
        }
        assert!(log.entries.capacity() >= 10_000);
        log.push(10_001, 0, 100);
        assert!(log.entries.capacity() <= 256);
        assert_eq!(after(&log, 9_901).unwrap().len(), 100);
        let old = log.retire(10_001);
        assert_eq!(old.entries.len(), 100);
        assert_eq!(
            (log.floor, log.cost, log.entries.capacity()),
            (10_001, 0, 0)
        );
    }
}
