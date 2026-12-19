//! Counters of the passive connections of a hub, for tests and benchmarks.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::server_core::passive::Fallback;

/// What the passive connections of a server did.
#[derive(Default)]
pub struct PassiveStats {
    /// Units built from a state's storage: a snapshot, a reset, one key.
    snapshots: AtomicU64,
    fallbacks: [AtomicU64; 2],
    /// The most payload bytes retained by one take journal.
    peak_pending: AtomicUsize,
    /// The most bytes a passive task held for the frames of one turn
    /// while it wrote them.
    peak_in_flight: AtomicUsize,
}

/// A copy of the counters at one moment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassiveCounts {
    /// Units built from a state's storage: a snapshot, a reset, one key.
    pub snapshots: u64,
    /// More take controls than their limit.
    pub control_limit: u64,
    /// A take operation the producer did not encode because no viewer was
    /// registered when it checked.
    pub encoding_gap: u64,
    /// The most payload bytes retained by one take journal.
    pub peak_pending: usize,
    /// The most bytes a passive task held for the frames of one turn
    /// while it wrote them.
    pub peak_in_flight: usize,
}

impl PassiveStats {
    /// Counts units built from a state's storage.
    pub(crate) fn snapshots(&self, count: usize) {
        self.snapshots.fetch_add(count as u64, Ordering::Relaxed);
    }

    /// Records a mark of an entry: why it fell back, and what it holds now.
    pub(crate) fn marked(&self, fallback: Option<Fallback>, pending: usize) {
        if let Some(fallback) = fallback {
            let index = fallback as usize;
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
            control_limit: fallback(0),
            encoding_gap: fallback(1),
            peak_pending: self.peak_pending.load(Ordering::Relaxed),
            peak_in_flight: self.peak_in_flight.load(Ordering::Relaxed),
        }
    }
}
