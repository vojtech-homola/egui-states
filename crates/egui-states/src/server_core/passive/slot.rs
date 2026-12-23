//! State versions, immutable encodings and private progress for each viewer.
//! Only event streams retain a queue here. Persistent state is read from
//! storage, which may keep a [`Log`](super::Log) of its latest changes.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use parking_lot::Mutex;

use crate::hashing::NoHashMap;
use crate::server_core::passive::{
    TAKE_CONTROL_LIMIT, TAKE_QUEUE_BYTES, TAKE_QUEUE_LEN, Update, update_len,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fallback {
    ControlLimit,
    Gap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Snapshot,
    Keyed,
    Takes,
}

/// A position refers to a complete version. For a numeric buffer, which can
/// roll, the surviving elements have logical indices in `front..end`.
#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) struct Position {
    pub seq: u64,
    pub front: usize,
    pub end: usize,
}

/// An immutable encoding. A patch is valid only for its exact predecessor.
/// A producer-published full replacement can serve any viewer.
pub(crate) struct Patch {
    pub from: Option<Position>,
    pub to: Position,
    pub bytes: Update,
}

impl Patch {
    /// For the same target prefer a producer's full replacement, then
    /// the most recent source. A lagging viewer cannot displace a patch
    /// that viewers keeping up with the stream can reuse.
    pub fn preferred_to(&self, old: &Self) -> bool {
        let rank = |p: &Patch| (p.to.seq, p.from.map_or(u64::MAX, |pos| pos.seq));
        rank(self) > rank(old)
    }

    pub fn applies(&self, pos: Position, head: u64) -> bool {
        self.to.seq == head && self.from.is_none_or(|from| from == pos)
    }
}

#[derive(Default)]
pub(crate) struct SnapshotSlot {
    pub cache: Mutex<Option<Patch>>,
}

#[derive(Default)]
pub(crate) struct KeyedSlot {
    pub cache: Mutex<KeyedCache>,
    pub reset: AtomicU64,
}

/// A collection can be much larger than the transfer window. Bound
/// retained encodings independently of the size of authoritative storage.
const KEYED_CACHE_BYTES: usize = 64 << 20;

#[derive(Default)]
pub(crate) struct KeyedCache {
    pub(super) entries: NoHashMap<u32, Patch>,
    bytes: usize,
}

impl KeyedCache {
    pub(super) fn insert(&mut self, key: u32, patch: Patch) {
        if self
            .entries
            .get(&key)
            .is_some_and(|old| !patch.preferred_to(old))
        {
            return;
        }
        self.remove(&key);
        let len = update_len(&patch.bytes);
        // Bypass a full cache without flushing unrelated hot keys.
        if len <= KEYED_CACHE_BYTES - self.bytes {
            self.bytes += len;
            self.entries.insert(key, patch);
        }
    }

    fn remove(&mut self, key: &u32) {
        if let Some(old) = self.entries.remove(key) {
            self.bytes -= update_len(&old.bytes);
            if self.entries.is_empty() && self.entries.capacity() > 256 {
                self.entries = Default::default();
            }
        }
    }
}

/// A removal or reset of a take state, queued in order with its takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TakeControl {
    Remove(u32),
    Reset,
}

#[cfg(debug_assertions)]
thread_local! {
    /// Slot mutexes currently held by this thread.
    static SLOT_LOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Fails in debug builds if a storage lock is taken while a slot mutex is held:
/// producers hold storage locks before locking a slot mutex.
#[inline]
pub(crate) fn assert_no_slot_lock() {
    #[cfg(debug_assertions)]
    SLOT_LOCKS.with(|locks| {
        assert_eq!(
            locks.get(),
            0,
            "a storage lock was taken while a passive slot mutex is held"
        );
    });
}

#[cfg(debug_assertions)]
struct SlotLockScope;

#[cfg(debug_assertions)]
impl SlotLockScope {
    #[inline]
    fn enter() -> Self {
        SLOT_LOCKS.with(|locks| locks.set(locks.get() + 1));
        Self
    }
}

#[cfg(debug_assertions)]
impl Drop for SlotLockScope {
    #[inline]
    fn drop(&mut self) {
        SLOT_LOCKS.with(|locks| locks.set(locks.get() - 1));
    }
}

/// Locks a slot mutex while tracking lock nesting in debug builds.
pub(crate) struct SlotGuard<'a, T> {
    guard: parking_lot::MutexGuard<'a, T>,
    #[cfg(debug_assertions)]
    _scope: SlotLockScope,
}

impl<T> std::ops::Deref for SlotGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> std::ops::DerefMut for SlotGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

#[inline]
pub(crate) fn lock_slot<T>(mutex: &Mutex<T>) -> SlotGuard<'_, T> {
    let guard = mutex.lock();
    SlotGuard {
        guard,
        #[cfg(debug_assertions)]
        _scope: SlotLockScope::enter(),
    }
}

/// Cache-line-padded per-state slot owned by [`Hub`](super::Hub).
#[repr(align(64))]
pub(crate) struct StateSlot {
    /// Monotonic sequence number of the latest change. Starts at 1 so a newly
    /// joined viewer at cursor 0 always triggers initial synchronization.
    pub(crate) seq: AtomicU64,
    // Cleared only during capture under the storage read lock. A producer
    // holding the write lock may reuse a version until a viewer observes it.
    dirty: AtomicBool,
    pub(crate) inner: SlotInner,
}

pub(crate) enum SlotInner {
    Snapshot(SnapshotSlot),
    Keyed(KeyedSlot),
    Takes(TakeSlot),
}

impl StateSlot {
    pub(crate) fn new(kind: Kind) -> Self {
        let inner = match kind {
            Kind::Snapshot => SlotInner::Snapshot(SnapshotSlot::default()),
            Kind::Keyed => SlotInner::Keyed(KeyedSlot::default()),
            Kind::Takes => SlotInner::Takes(TakeSlot::default()),
        };
        Self {
            seq: AtomicU64::new(1),
            dirty: AtomicBool::new(false),
            inner,
        }
    }

    #[inline]
    pub(crate) fn seq(&self) -> u64 {
        self.seq.load(Ordering::SeqCst)
    }

    /// Releases cached encoded bytes once no passive clients are connected.
    pub(crate) fn clear_cache(&self) {
        match &self.inner {
            SlotInner::Snapshot(s) => *lock_slot(&s.cache) = None,
            SlotInner::Keyed(k) => *lock_slot(&k.cache) = KeyedCache::default(),
            SlotInner::Takes(t) => {
                let mut j = lock_slot(&t.journal);
                j.clear_queue();
                j.round_seq = j.seq;
            }
        }
    }

    /// Called only under the storage write lock. After the first change in a
    /// burst no other producer work is needed to wake readers.
    pub fn change(&self) -> (u64, bool) {
        let seq = self.seq.load(Ordering::Relaxed);
        if self.dirty.load(Ordering::Relaxed) {
            return (seq, false);
        }
        self.dirty.store(true, Ordering::Relaxed);
        self.seq.store(seq + 1, Ordering::SeqCst);
        (seq + 1, true)
    }

    /// The caller has acquired the storage lock. A later write must get a
    /// distinct version even while encoding this capture outside the lock.
    pub fn capture(&self) -> u64 {
        self.dirty.store(false, Ordering::Relaxed);
        self.seq()
    }

    /// Publish an already encoded full replacement. Unlike a dirty mark this
    /// is directly observable without reading storage, so seal its version.
    pub fn replace(
        &self,
        key: Option<u32>,
        bytes: Option<&Update>,
        end: usize,
        viewers: &AtomicUsize,
    ) -> u64 {
        let seq = self.seq.load(Ordering::Relaxed) + 1;
        // The last viewer can leave while the producer encodes. Recheck
        // inside the same lock used to release the cache on disconnect.
        let patch = || {
            bytes
                .filter(|_| viewers.load(Ordering::Acquire) != 0)
                .map(|bytes| Patch {
                    from: None,
                    to: Position { seq, front: 0, end },
                    bytes: bytes.clone(),
                })
        };
        // Publish the version before clearing a cached encoding, so a
        // concurrent older capture cannot restore it after a reset.
        self.dirty.store(false, Ordering::Relaxed);
        self.seq.store(seq, Ordering::SeqCst);
        match (&self.inner, key) {
            (SlotInner::Snapshot(slot), None) => {
                let mut cache = lock_slot(&slot.cache);
                *cache = patch();
            }
            (SlotInner::Keyed(slot), Some(key)) => {
                let mut cache = lock_slot(&slot.cache);
                if let Some(patch) = patch() {
                    cache.insert(key, patch);
                } else {
                    cache.remove(&key);
                }
            }
            (SlotInner::Keyed(slot), None) => {
                *lock_slot(&slot.cache) = KeyedCache::default();
                slot.reset.store(seq, Ordering::Release);
            }
            _ => unreachable!(),
        }
        seq
    }

    /// The last viewer can leave after the producer checked the count.
    /// Recheck under the lock that `clear_cache` uses on disconnect.
    fn journal_for_viewers(&self, viewers: &AtomicUsize) -> Option<SlotGuard<'_, TakeJournal>> {
        let SlotInner::Takes(t) = &self.inner else {
            unreachable!("take operation on persistent state");
        };
        let journal = lock_slot(&t.journal);
        (viewers.load(Ordering::Acquire) != 0).then_some(journal)
    }

    pub(crate) fn mark_take(
        &self,
        key: u32,
        take: Option<&Update>,
        cached: bool,
        viewers: &AtomicUsize,
    ) -> (Option<Fallback>, usize) {
        let Some(mut j) = self.journal_for_viewers(viewers) else {
            return (None, 0);
        };
        let next = j.seq + 1;
        j.seq = next;
        j.forget_key(key);
        if cached {
            j.cached.insert(key, next);
        }
        let fb = match take {
            Some(update) => {
                let len = update_len(update);
                j.queue.push_back((
                    next,
                    TakeRecord::Take {
                        key,
                        update: update.clone(),
                        bytes: len,
                    },
                ));
                j.takes += 1;
                j.bytes += len;
                while (j.takes > TAKE_QUEUE_LEN || j.bytes > TAKE_QUEUE_BYTES) && j.takes > 1 {
                    let pos = j
                        .queue
                        .iter()
                        .position(|(_, r)| matches!(r, TakeRecord::Take { .. }))
                        .expect("counted takes have queue records");
                    let Some((seq, TakeRecord::Take { key, bytes, .. })) = j.queue.remove(pos)
                    else {
                        unreachable!()
                    };
                    j.takes -= 1;
                    j.bytes -= bytes;
                    // Keep a position only if the cache still holds this
                    // exact take. One entry per live key, no payload copies.
                    if j.cached.get(&key) == Some(&seq) {
                        j.recovery.insert(seq, key);
                    }
                }
                None
            }
            // Unencoded uncached event is dropped without starting a new round.
            None if !cached => None,
            // Unencoded cached take reaches viewers through a new cache round.
            None => {
                j.clear_queue();
                j.round_seq = next;
                Some(Fallback::Gap)
            }
        };
        let pending = j.bytes;
        self.seq.store(next, Ordering::SeqCst);
        (fb, pending)
    }

    /// Marks a removal or reset of a take state.
    pub(crate) fn mark_take_control(
        &self,
        control: TakeControl,
        message: Option<&Update>,
        viewers: &AtomicUsize,
    ) -> (Option<Fallback>, usize) {
        let Some(mut j) = self.journal_for_viewers(viewers) else {
            return (None, 0);
        };
        let next = j.seq + 1;
        j.seq = next;
        let Some(message) = message else {
            j.clear_queue();
            j.round_seq = next;
            self.seq.store(next, Ordering::SeqCst);
            return (Some(Fallback::Gap), 0);
        };
        match control {
            TakeControl::Reset => j.clear_queue(),
            TakeControl::Remove(key) => j.forget_key(key),
        }
        let fallback = (j.controls == TAKE_CONTROL_LIMIT).then(|| {
            j.evict_oldest_control();
            Fallback::ControlLimit
        });
        j.queue.push_back((
            next,
            TakeRecord::Control {
                control,
                update: message.clone(),
            },
        ));
        j.controls += 1;
        let pending = j.bytes;
        self.seq.store(next, Ordering::SeqCst);
        (fallback, pending)
    }
}

pub(crate) enum TakeRecord {
    Take {
        key: u32,
        update: Update,
        bytes: usize,
    },
    Control {
        control: TakeControl,
        update: Update,
    },
}

pub(crate) struct TakeSlot {
    pub(crate) journal: Mutex<TakeJournal>,
}

impl Default for TakeSlot {
    fn default() -> Self {
        Self {
            journal: Mutex::new(TakeJournal {
                seq: 1,
                round_seq: 1,
                queue: VecDeque::new(),
                cached: Default::default(),
                recovery: BTreeMap::new(),
                takes: 0,
                controls: 0,
                bytes: 0,
            }),
        }
    }
}

pub(crate) struct TakeJournal {
    pub(crate) seq: u64,
    pub(crate) round_seq: u64,
    pub(crate) queue: VecDeque<(u64, TakeRecord)>,
    // Key -> latest cached take. The reverse index includes only entries
    // whose payload was evicted, so a lagging viewer can merge them in order.
    pub(crate) cached: NoHashMap<u32, u64>,
    pub(crate) recovery: BTreeMap<u64, u32>,
    pub(crate) takes: usize,
    pub(crate) controls: usize,
    pub(crate) bytes: usize,
}

impl TakeJournal {
    /// Skip the prefix of a full journal that a viewer already received.
    pub(crate) fn after(&self, seq: u64) -> impl Iterator<Item = &(u64, TakeRecord)> {
        let start = self.queue.partition_point(|(s, _)| *s <= seq);
        self.queue.range(start..)
    }

    /// Only viewers behind the discarded control must reload from storage.
    /// No viewer can replay earlier takes once this boundary advances.
    fn evict_oldest_control(&mut self) {
        loop {
            let (seq, record) = self.queue.pop_front().expect("counted control");
            match record {
                TakeRecord::Take { key, bytes, .. } => {
                    self.takes -= 1;
                    self.bytes -= bytes;
                    if self.cached.get(&key) == Some(&seq) {
                        self.cached.remove(&key);
                    }
                }
                TakeRecord::Control { .. } => {
                    self.controls -= 1;
                    self.round_seq = seq;
                    break;
                }
            }
        }
        while let Some((&seq, &key)) = self.recovery.first_key_value()
            && seq <= self.round_seq
        {
            self.recovery.pop_first();
            self.cached.remove(&key);
        }
    }

    fn forget_key(&mut self, key: u32) {
        if let Some(seq) = self.cached.remove(&key) {
            self.recovery.remove(&seq);
        }
    }

    fn clear_queue(&mut self) {
        self.queue.clear();
        self.cached = Default::default();
        self.recovery.clear();
        self.takes = 0;
        self.controls = 0;
        self.bytes = 0;
    }
}

/// Private per-connection synchronization position for one mirrored state.
///
/// Owned exclusively by the connection's passive task: zero locks, zero atomics,
/// and zero shared cache lines with producers.
pub(crate) enum Cursor {
    Whole(Position),
    Keyed(KeyedCursor),
    Takes(TakeCursor),
}

#[derive(Default)]
pub(crate) struct KeyedCursor {
    /// Version at which we last compared the keys. Finish a sweep before
    /// starting another so a frequently changing key cannot starve the rest.
    pub seq: u64,
    pub pending: VecDeque<u32>,
    pub known: NoHashMap<u32, Position>,
}

#[derive(Default)]
pub(crate) struct TakeCursor {
    pub(crate) seq: u64,
    pub(crate) cached: VecDeque<u32>,
    pub(crate) cached_seq: u64,
}

impl Cursor {
    pub(crate) fn new(kind: Kind) -> Self {
        match kind {
            Kind::Snapshot => Self::Whole(Position::default()),
            Kind::Keyed => Self::Keyed(KeyedCursor::default()),
            Kind::Takes => Self::Takes(TakeCursor::default()),
        }
    }

    /// Whether this cursor has pending work relative to `slot`.
    #[inline]
    pub(crate) fn is_dirty(&self, slot: &StateSlot) -> bool {
        let head = slot.seq();
        match self {
            Self::Whole(pos) => pos.seq != head,
            Self::Keyed(k) => !k.pending.is_empty() || k.seq != head,
            Self::Takes(t) => !t.cached.is_empty() || t.seq != head,
        }
    }
}

#[test]
fn keyed_encodings_are_bounded_and_prefer_the_latest_source() {
    use bytes::Bytes;
    // The patches reference the same allocation. Account for each as if
    // it belonged to a different live key.
    let bytes: Update = vec![(Bytes::from(vec![0; 1 << 20]), false)].into();
    let patch = |from: u64| Patch {
        from: Some(Position {
            seq: from,
            ..Default::default()
        }),
        to: Position {
            seq: 10,
            ..Default::default()
        },
        bytes: bytes.clone(),
    };
    let mut cache = KeyedCache::default();
    for key in 0..100 {
        cache.insert(key, patch(8));
    }
    assert_eq!(cache.bytes, KEYED_CACHE_BYTES);
    assert_eq!(cache.entries.len(), KEYED_CACHE_BYTES >> 20);
    cache.insert(0, patch(1));
    assert_eq!(cache.entries[&0].from.unwrap().seq, 8);
    cache.remove(&0);
    cache.insert(99, patch(2));
    assert_eq!(cache.bytes, KEYED_CACHE_BYTES);
    assert!(cache.entries.contains_key(&99));
}
