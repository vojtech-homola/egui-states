//! Counters of the passive connections of a hub, for tests and benchmarks.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::server_core::passive::Fallback;

/// What the passive connections of a server did.
#[derive(Default)]
pub struct PassiveStats {
    /// Units built from a state's storage: a snapshot, a reset, one key.
    snapshots: AtomicU64,
    /// Fallbacks to a snapshot, by reason, in the order of
    /// [`Fallback::ALL`].
    fallbacks: [AtomicU64; 6],
    /// The most bytes one entry held for a connection.
    peak_pending: AtomicUsize,
    /// The most bytes a passive thread held for the frames of one turn
    /// while it wrote them.
    peak_in_flight: AtomicUsize,
}

/// A copy of the counters at one moment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassiveCounts {
    /// Units built from a state's storage: a snapshot, a reset, one key.
    pub snapshots: u64,
    /// More queued updates than the queue's limit.
    pub overflow_count: u64,
    /// Queued updates that reached the state's size.
    pub overflow_bytes: u64,
    /// A pending base far larger than the state had become.
    pub stale_base: u64,
    /// A keyed entry that tracked too many keys or held too much.
    pub keyed_collapse: u64,
    /// More take controls than their limit.
    pub control_limit: u64,
    /// A change the producer did not encode, because no passive client was
    /// registered when it checked.
    pub encoding_gap: u64,
    /// The most bytes one entry held for a connection.
    pub peak_pending: usize,
    /// The most bytes a passive thread held for the frames of one turn
    /// while it wrote them.
    pub peak_in_flight: usize,
}

impl PassiveCounts {
    /// Every fallback to a snapshot except the encoding gap, which only a
    /// joining client meets.
    pub fn fallbacks(&self) -> u64 {
        self.overflow_count
            + self.overflow_bytes
            + self.stale_base
            + self.keyed_collapse
            + self.control_limit
    }
}

impl PassiveStats {
    /// Counts units built from a state's storage.
    pub(crate) fn snapshots(&self, count: usize) {
        self.snapshots.fetch_add(count as u64, Ordering::Relaxed);
    }

    /// Records a mark of an entry: why it fell back, and what it holds now.
    pub(crate) fn marked(&self, fallback: Option<Fallback>, pending: usize) {
        if let Some(fallback) = fallback {
            let index = Fallback::ALL
                .iter()
                .position(|reason| *reason == fallback)
                .unwrap_or_default();
            self.fallbacks[index].fetch_add(1, Ordering::Relaxed);
        }
        self.peak_pending.fetch_max(pending, Ordering::Relaxed);
    }

    /// Records the bytes a turn holds while they are written.
    pub(crate) fn in_flight(&self, bytes: usize) {
        self.peak_in_flight.fetch_max(bytes, Ordering::Relaxed);
    }

    /// The counters now.
    pub fn counts(&self) -> PassiveCounts {
        let fallback = |reason: usize| self.fallbacks[reason].load(Ordering::Relaxed);
        PassiveCounts {
            snapshots: self.snapshots.load(Ordering::Relaxed),
            overflow_count: fallback(0),
            overflow_bytes: fallback(1),
            stale_base: fallback(2),
            keyed_collapse: fallback(3),
            control_limit: fallback(4),
            encoding_gap: fallback(5),
            peak_pending: self.peak_pending.load(Ordering::Relaxed),
            peak_in_flight: self.peak_in_flight.load(Ordering::Relaxed),
        }
    }
}
