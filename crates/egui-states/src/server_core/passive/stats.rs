//! Counters of the passive connections of a hub, for tests and benchmarks.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// What the passive connections of a server did.
#[derive(Default)]
pub struct PassiveStats {
    /// Snapshots built: a whole state, a reset, or one key.
    snapshots: AtomicU64,
    /// The largest number of bytes a passive thread held for the frames of
    /// one turn while it wrote them.
    peak_in_flight: AtomicUsize,
}

/// A copy of the counters at one moment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassiveCounts {
    /// Snapshots built: a whole state, a reset, or one key.
    pub snapshots: u64,
    /// The largest number of bytes a passive thread held for the frames of
    /// one turn while it wrote them.
    pub peak_in_flight: usize,
}

impl PassiveStats {
    /// Counts a snapshot.
    pub(crate) fn snapshot(&self) {
        self.snapshots.fetch_add(1, Ordering::Relaxed);
    }

    /// Records the bytes a turn holds while they are written.
    pub(crate) fn in_flight(&self, bytes: usize) {
        self.peak_in_flight.fetch_max(bytes, Ordering::Relaxed);
    }

    /// The counters now.
    pub fn counts(&self) -> PassiveCounts {
        PassiveCounts {
            snapshots: self.snapshots.load(Ordering::Relaxed),
            peak_in_flight: self.peak_in_flight.load(Ordering::Relaxed),
        }
    }
}
