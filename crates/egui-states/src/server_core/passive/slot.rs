//! Shared per-state versioned slots and per-viewer cursors.
//!
//! Instead of producers pushing into `N` per-connection mutexes, every
//! mirrored state owns one shared [`StateSlot`] inside [`Hub`](super::Hub),
//! and each passive connection owns a private `Vec<Cursor>` on its task.
//!
//! - **Producers** are O(1) regardless of the number of passive clients, and
//!   never lock `Hub::conns`.
//! - **Snapshot-only states** (`Value`, `ValueStatic`) only bump a cache-line-
//!   padded `AtomicU64` sequence number on the producer path, and share a
//!   single cached encoded snapshot across all passive viewers.
//! - **Whole states with partial updates** (`VecState`, `MapState`, `Data`,
//!   `Image`), **keyed states** (`DataMulti`, `ImageMulti`), and **take
//!   states** (`ValueTake`, `DataTake`, `DataMultiTake`) keep one bounded
//!   shared journal per state, so memory is O(1) per state rather than O(N),
//!   and snapshots built by one viewer are cached for all others.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::Mutex;

use crate::hashing::{NoHashMap, NoHashSet};
use crate::server_core::passive::{
    ITEM_QUEUE_LIMIT, KEY_SLACK, QUEUE_BYTES_FLOOR, TAKE_CONTROL_LIMIT, TAKE_QUEUE_BYTES,
    TAKE_QUEUE_LEN, UPDATE_QUEUE_LIMIT, Update, update_len,
};

/// Keys an empty keyed journal keeps room for; a larger backing store left by
/// a state that once held many keys is freed on collapse or cache clear.
pub(crate) const KEPT_KEYS: usize = 64;

/// Why a journal dropped its queued updates or base in favor of snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fallback {
    /// More queued updates than `UPDATE_QUEUE_LIMIT`, or `ITEM_QUEUE_LIMIT`
    /// item changes of a collection.
    Count,
    /// Queued updates reached the state's size.
    Bytes,
    /// A pending base became far larger than the state.
    StaleBase,
    /// A keyed journal tracked too many keys or held too many bytes.
    Collapse,
    /// More take controls than `TAKE_CONTROL_LIMIT`.
    ControlLimit,
    /// The producer did not encode its change: no passive client was
    /// registered when it checked, or the change needed stored data.
    Gap,
}

#[cfg(any(test, feature = "bench"))]
impl Fallback {
    /// Every reason, in the order the stats counters keep them.
    pub(crate) const ALL: [Self; 6] = [
        Self::Count,
        Self::Bytes,
        Self::StaleBase,
        Self::Collapse,
        Self::ControlLimit,
        Self::Gap,
    ];
}

/// The shape of a mirrored state's shared slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Whole-state snapshot only (`Value`, `ValueStatic`): lock-free producer
    /// sequence bump + shared encoded snapshot cache.
    Snapshot,
    /// Whole state with shared base and partial updates (`VecState`,
    /// `MapState`, `Image`, `Data`).
    Whole,
    /// Keyed state (`ImageMulti`, `DataMulti`).
    Keyed,
    /// Take state (`ValueTake`, `DataTake`, `DataMultiTake`).
    Takes,
}

/// How a keyed producer changed one key.
#[derive(Clone, Copy)]
pub(crate) enum KeyChange<'a> {
    /// The key's content or its removal must be read from storage.
    Full,
    /// A set of the whole key.
    Base(Option<&'a Update>),
    /// A partial change of the key.
    Update(Option<&'a Update>),
}

/// What a keyed producer knows under its storage lock after its change.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct KeyedSize {
    /// Encoded size of the changed key; 0 when it was removed.
    pub(crate) key: usize,
    /// Encoded size of the whole state.
    pub(crate) state: usize,
    /// Number of keys currently in the state.
    pub(crate) keys: usize,
}

/// Updates the running `total` of a keyed state whose changed key went from
/// `before` to `after` bytes, and returns the sizes its mark needs.
pub(crate) fn sized(total: &mut usize, before: usize, after: usize, keys: usize) -> KeyedSize {
    *total = *total - before + after;
    KeyedSize {
        key: after,
        state: *total,
        keys,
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
    pub(crate) inner: SlotInner,
}

pub(crate) enum SlotInner {
    Snapshot(SnapshotSlot),
    Whole(WholeSlot),
    Keyed(KeyedSlot),
    Takes(TakeSlot),
}

impl StateSlot {
    pub(crate) fn new(kind: Kind) -> Self {
        let inner = match kind {
            Kind::Snapshot => SlotInner::Snapshot(SnapshotSlot::default()),
            Kind::Whole => SlotInner::Whole(WholeSlot::default()),
            Kind::Keyed => SlotInner::Keyed(KeyedSlot::default()),
            Kind::Takes => SlotInner::Takes(TakeSlot::default()),
        };
        Self {
            seq: AtomicU64::new(1),
            inner,
        }
    }

    #[inline]
    pub(crate) fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// Releases cached encoded bytes once no passive clients are connected.
    pub(crate) fn clear_cache(&self) {
        match &self.inner {
            SlotInner::Snapshot(s) => *lock_slot(&s.cache) = None,
            SlotInner::Whole(w) => {
                let mut j = lock_slot(&w.journal);
                let cur = j.seq.max(self.seq.load(Ordering::Acquire));
                j.seq = cur;
                j.clear_contents();
                w.item_burst.store(false, Ordering::Release);
                w.last_read_seq.store(cur, Ordering::Release);
            }
            SlotInner::Keyed(k) => {
                let mut j = lock_slot(&k.journal);
                let seq = j.seq;
                j.collapse_at(seq);
            }
            SlotInner::Takes(t) => {
                let mut j = lock_slot(&t.journal);
                j.clear_queue();
                j.round_seq = j.seq;
            }
        }
    }

    /// Marks the state changed as a whole (requires snapshot).
    #[inline]
    pub(crate) fn mark_full(&self) -> (Option<Fallback>, usize) {
        match &self.inner {
            SlotInner::Snapshot(_) => {
                // Producer holds the state's storage write lock; no concurrent producer.
                let next = self.seq.load(Ordering::Relaxed) + 1;
                self.seq.store(next, Ordering::SeqCst);
                (None, 0)
            }
            SlotInner::Whole(w) => {
                let mut j = lock_slot(&w.journal);
                let next = j.seq.max(self.seq.load(Ordering::Relaxed)) + 1;
                j.seq = next;
                j.clear_contents();
                w.item_burst.store(false, Ordering::Release);
                self.seq.store(next, Ordering::SeqCst);
                (None, 0)
            }
            SlotInner::Keyed(k) => {
                let mut j = lock_slot(&k.journal);
                let next = j.seq + 1;
                j.seq = next;
                j.reset_seq = next;
                j.collapse_at(next);
                self.seq.store(next, Ordering::SeqCst);
                (None, 0)
            }
            SlotInner::Takes(t) => {
                let mut j = lock_slot(&t.journal);
                let next = j.seq + 1;
                j.seq = next;
                j.round_seq = next;
                j.clear_queue();
                self.seq.store(next, Ordering::SeqCst);
                (None, 0)
            }
        }
    }

    /// Marks a whole-state set with a shared encoded `base` (or `None` on gap).
    pub(crate) fn mark_base(&self, base: Option<&Update>) -> (Option<Fallback>, usize) {
        let SlotInner::Whole(w) = &self.inner else {
            return self.mark_full();
        };
        let mut j = lock_slot(&w.journal);
        let next = j.seq.max(self.seq.load(Ordering::Relaxed)) + 1;
        j.seq = next;
        j.updates.clear();
        j.updates_bytes = 0;
        j.updates_prev_seq = next;
        w.item_burst.store(false, Ordering::Release);
        let (fb, pending) = match base {
            Some(base) => {
                let len = update_len(base);
                j.base = Some(base.clone());
                j.base_seq = next;
                j.base_bytes = len;
                j.base_contiguous = true;
                (None, len)
            }
            None => {
                j.base = None;
                j.base_seq = 0;
                j.base_bytes = 0;
                j.base_contiguous = false;
                (Some(Fallback::Gap), 0)
            }
        };
        self.seq.store(next, Ordering::SeqCst);
        (fb, pending)
    }

    /// Marks a partial update of a whole state.
    pub(crate) fn mark_update(
        &self,
        update: Option<&Update>,
        full_size: usize,
    ) -> (Option<Fallback>, usize) {
        let SlotInner::Whole(w) = &self.inner else {
            return self.mark_full();
        };
        let mut j = lock_slot(&w.journal);
        let next = j.seq.max(self.seq.load(Ordering::Relaxed)) + 1;
        let fb = j.push_update_at(next, update, full_size, UPDATE_QUEUE_LIMIT);
        let pending = j.pending();
        self.seq.store(next, Ordering::SeqCst);
        (fb, pending)
    }

    /// Marks an item change of a collection (`VecState` / `MapState`).
    ///
    /// Once a burst exceeds [`ITEM_QUEUE_LIMIT`], further item changes skip
    /// both `build()` and locking the journal, bumping only the atomic `seq`
    /// until a viewer caches a fresh snapshot.
    pub(crate) fn mark_item(
        &self,
        build: impl FnOnce() -> Option<Update>,
        full_size: usize,
    ) -> (Option<Fallback>, usize) {
        let SlotInner::Whole(w) = &self.inner else {
            return self.mark_full();
        };
        if w.item_burst.load(Ordering::Relaxed) {
            let next = self.seq.load(Ordering::Relaxed) + 1;
            self.seq.store(next, Ordering::SeqCst);
            return (None, 0);
        }
        let mut j = lock_slot(&w.journal);
        if w.item_burst.load(Ordering::Relaxed) {
            let next = j.seq.max(self.seq.load(Ordering::Relaxed)) + 1;
            j.seq = next;
            self.seq.store(next, Ordering::SeqCst);
            return (None, 0);
        }
        let next = j.seq.max(self.seq.load(Ordering::Relaxed)) + 1;
        let last_read = w.last_read_seq.load(Ordering::Acquire);
        if next.saturating_sub(last_read) > ITEM_QUEUE_LIMIT as u64 {
            j.seq = next;
            j.clear_contents();
            w.item_burst.store(true, Ordering::Release);
            self.seq.store(next, Ordering::SeqCst);
            return (Some(Fallback::Count), 0);
        }
        let update = build();
        let fb = j.push_update_at(next, update.as_ref(), full_size, ITEM_QUEUE_LIMIT);
        let entered_burst = matches!(
            fb,
            Some(Fallback::Bytes | Fallback::Gap | Fallback::StaleBase)
        );
        if entered_burst {
            j.clear_contents();
            w.item_burst.store(true, Ordering::Release);
        }
        let fb = if entered_burst { fb } else { None };
        let pending = j.pending();
        self.seq.store(next, Ordering::SeqCst);
        (fb, pending)
    }

    /// Marks a change to one `key` of a keyed state.
    pub(crate) fn mark_key(
        &self,
        key: u32,
        change: KeyChange<'_>,
        size: KeyedSize,
    ) -> (Option<Fallback>, usize) {
        let SlotInner::Keyed(k) = &self.inner else {
            return self.mark_full();
        };
        let mut j = lock_slot(&k.journal);
        let next = j.seq + 1;
        j.seq = next;
        let min_log_seq = j.min_log_seq;
        let entry = j
            .keys
            .entry(key)
            .or_insert_with(|| WholeJournal::at(min_log_seq));
        let before = (entry.updates_bytes, entry.base_bytes);
        let fb = match change {
            KeyChange::Full => {
                entry.seq = next;
                entry.clear_contents();
                None
            }
            KeyChange::Base(Some(base)) => {
                let len = update_len(base);
                entry.seq = next;
                entry.base = Some(base.clone());
                entry.base_seq = next;
                entry.base_bytes = len;
                entry.base_contiguous = true;
                entry.updates.clear();
                entry.updates_bytes = 0;
                entry.updates_prev_seq = next;
                None
            }
            KeyChange::Update(Some(update)) => {
                entry.push_update_at(next, Some(update), size.key, UPDATE_QUEUE_LIMIT)
            }
            KeyChange::Base(None) | KeyChange::Update(None) => {
                entry.seq = next;
                entry.clear_contents();
                Some(Fallback::Gap)
            }
        };
        let (after_q, after_b) = (entry.updates_bytes, entry.base_bytes);
        j.queued_bytes = j.queued_bytes - before.0 + after_q;
        j.based_bytes = j.based_bytes - before.1 + after_b;
        j.log.push_back((next, key));

        let limit = size.state.max(QUEUE_BYTES_FLOOR);
        let max_keys = 2 * size.keys + KEY_SLACK;
        if j.keys.len() > max_keys || j.queued_bytes >= limit || j.based_bytes > 2 * limit {
            j.collapse_at(next);
            self.seq.store(next, Ordering::SeqCst);
            return (Some(Fallback::Collapse), 0);
        }
        let max_log = (max_keys * 4).max(256);
        while j.log.len() > max_log {
            if let Some((evicted_seq, _)) = j.log.pop_front() {
                j.min_log_seq = j.min_log_seq.max(evicted_seq);
            }
        }
        let pending = j.queued_bytes + j.based_bytes;
        self.seq.store(next, Ordering::SeqCst);
        (fb, pending)
    }

    /// Marks a take event.
    pub(crate) fn mark_take(
        &self,
        key: u32,
        take: Option<&Update>,
        cached: bool,
    ) -> (Option<Fallback>, usize) {
        let SlotInner::Takes(t) = &self.inner else {
            return self.mark_full();
        };
        let mut j = lock_slot(&t.journal);
        let next = j.seq + 1;
        j.seq = next;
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
                    if let Some(pos) = j
                        .queue
                        .iter()
                        .position(|(_, r)| matches!(r, TakeRecord::Take { .. }))
                    {
                        if let Some((_, TakeRecord::Take { bytes, .. })) = j.queue.remove(pos) {
                            j.takes -= 1;
                            j.bytes -= bytes;
                        }
                    } else {
                        break;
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
    ) -> (Option<Fallback>, usize) {
        let SlotInner::Takes(t) = &self.inner else {
            return self.mark_full();
        };
        let mut j = lock_slot(&t.journal);
        let next = j.seq + 1;
        j.seq = next;
        let Some(message) = message else {
            j.clear_queue();
            j.round_seq = next;
            self.seq.store(next, Ordering::SeqCst);
            return (Some(Fallback::Gap), 0);
        };
        if matches!(control, TakeControl::Reset) {
            j.clear_queue();
        }
        if j.controls == TAKE_CONTROL_LIMIT {
            j.clear_queue();
            j.round_seq = next;
            self.seq.store(next, Ordering::SeqCst);
            return (Some(Fallback::ControlLimit), 0);
        }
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
        (None, pending)
    }
}

#[derive(Default)]
pub(crate) struct SnapshotSlot {
    pub(crate) cache: Mutex<Option<(u64, Update)>>,
}

pub(crate) struct WholeSlot {
    /// Set once an item burst overflows `ITEM_QUEUE_LIMIT`; producers then bump
    /// `seq` lock-free until a viewer caches a snapshot of the latest state.
    pub(crate) item_burst: AtomicBool,
    /// Highest sequence number observed by any passive viewer (`try_read` or
    /// `cache_snapshot`), so `mark_item` only enters burst mode when more than
    /// `ITEM_QUEUE_LIMIT` unread items accumulate.
    pub(crate) last_read_seq: AtomicU64,
    pub(crate) journal: Mutex<WholeJournal>,
}

impl Default for WholeSlot {
    fn default() -> Self {
        Self {
            item_burst: AtomicBool::new(false),
            last_read_seq: AtomicU64::new(1),
            journal: Mutex::new(WholeJournal::default()),
        }
    }
}

/// Shared base + sliding window of partial updates for a whole state or one key
/// of a keyed state.
pub(crate) struct WholeJournal {
    /// Latest sequence number applied to this state or key.
    pub(crate) seq: u64,
    /// Sequence number of `base`, when `base` is `Some`.
    pub(crate) base_seq: u64,
    /// Shared encoding of the full content at `base_seq` (from a set or cached
    /// snapshot).
    pub(crate) base: Option<Update>,
    pub(crate) base_bytes: usize,
    /// Whether `base` followed by `updates` forms a contiguous sequence with no
    /// evicted updates in between.
    pub(crate) base_contiguous: bool,
    /// The sequence number immediately preceding `updates.front()` for this
    /// state/key. Any viewer with `cursor >= updates_prev_seq` (and `> 0`) can
    /// catch up using only `updates` without a snapshot.
    pub(crate) updates_prev_seq: u64,
    /// Partial updates in strictly increasing sequence order.
    pub(crate) updates: VecDeque<(u64, Update, usize)>,
    pub(crate) updates_bytes: usize,
}

impl Default for WholeJournal {
    fn default() -> Self {
        Self::at(1)
    }
}

impl WholeJournal {
    pub(crate) fn at(seq: u64) -> Self {
        Self {
            seq,
            base_seq: 0,
            base: None,
            base_bytes: 0,
            base_contiguous: false,
            updates_prev_seq: seq,
            updates: VecDeque::new(),
            updates_bytes: 0,
        }
    }

    pub(crate) fn pending(&self) -> usize {
        self.base_bytes + self.updates_bytes
    }

    pub(crate) fn clear_contents(&mut self) {
        self.base = None;
        self.base_seq = 0;
        self.base_bytes = 0;
        self.base_contiguous = false;
        self.updates.clear();
        self.updates_bytes = 0;
        self.updates_prev_seq = self.seq;
    }

    fn drop_base(&mut self) {
        self.base = None;
        self.base_seq = 0;
        self.base_bytes = 0;
        self.base_contiguous = false;
    }

    pub(crate) fn push_update_at(
        &mut self,
        next: u64,
        update: Option<&Update>,
        full_size: usize,
        count_limit: usize,
    ) -> Option<Fallback> {
        let prev_seq = self.seq;
        self.seq = next;
        let Some(update) = update else {
            self.clear_contents();
            return Some(Fallback::Gap);
        };
        let len = update_len(update);
        let limit = full_size.max(QUEUE_BYTES_FLOOR);
        if len >= limit {
            self.clear_contents();
            return Some(Fallback::Bytes);
        }
        if self.updates.is_empty() {
            self.updates_prev_seq = prev_seq;
        }
        let had_base = self.base.is_some();
        self.updates.push_back((next, update.clone(), len));
        self.updates_bytes += len;

        let mut fallback = None;
        while self.updates.len() > count_limit {
            if let Some((evicted_seq, _, old)) = self.updates.pop_front() {
                self.updates_bytes -= old;
                self.updates_prev_seq = evicted_seq;
            }
            self.drop_base();
            if had_base || self.updates.len() == count_limit {
                fallback = Some(Fallback::Count);
            }
        }
        while self.updates_bytes >= limit && !self.updates.is_empty() {
            if let Some((evicted_seq, _, old)) = self.updates.pop_front() {
                self.updates_bytes -= old;
                self.updates_prev_seq = evicted_seq;
            }
            self.drop_base();
            fallback = fallback.or(Some(Fallback::Bytes));
        }
        if self.base.is_some()
            && (self.base_bytes > 2 * limit
                || self.base_bytes + self.updates_bytes > limit + QUEUE_BYTES_FLOOR)
        {
            self.drop_base();
            fallback = fallback.or(Some(Fallback::StaleBase));
        }
        fallback
    }

    /// Tries to satisfy a viewer at `cursor` from this journal without touching
    /// storage. Returns `Some((messages, new_seq))` if satisfied, or `None` if
    /// the viewer needs a snapshot.
    pub(crate) fn try_read(&self, cursor: u64) -> Option<(Vec<Update>, u64)> {
        if cursor >= self.seq {
            return Some((Vec::new(), self.seq));
        }
        // Case A: Cached/set `base` strictly newer than `cursor`, contiguous with `updates`.
        if let Some(base) = &self.base
            && self.base_contiguous
            && cursor < self.base_seq
        {
            let mut out = Vec::with_capacity(1 + self.updates.len());
            out.push(base.clone());
            for (_, u, _) in &self.updates {
                out.push(u.clone());
            }
            return Some((out, self.seq));
        }
        // Case B: Viewer already has a prior state and sits inside the contiguous
        // `updates` window.
        if cursor > 0 && !self.updates.is_empty() && cursor >= self.updates_prev_seq {
            let mut out = Vec::new();
            for (s, u, _) in &self.updates {
                if *s > cursor {
                    out.push(u.clone());
                }
            }
            return Some((out, self.seq));
        }
        None
    }

    /// Caches a snapshot built at `snap_seq` so sibling passive viewers reuse it.
    pub(crate) fn cache_snapshot(&mut self, snap_seq: u64, snap: &Update) {
        if self.seq <= snap_seq {
            self.seq = snap_seq;
            self.base = Some(snap.clone());
            self.base_seq = snap_seq;
            self.base_bytes = update_len(snap);
            self.base_contiguous = true;
            self.updates.clear();
            self.updates_bytes = 0;
            self.updates_prev_seq = snap_seq;
        } else if self.base.is_none()
            && !self.updates.is_empty()
            && self.updates_prev_seq <= snap_seq
            && self.updates.front().is_some_and(|u| u.0 > snap_seq)
        {
            self.base = Some(snap.clone());
            self.base_seq = snap_seq;
            self.base_bytes = update_len(snap);
            self.base_contiguous = true;
        }
    }
}

pub(crate) struct KeyedSlot {
    pub(crate) journal: Mutex<KeyedJournal>,
}

impl Default for KeyedSlot {
    fn default() -> Self {
        Self {
            journal: Mutex::new(KeyedJournal {
                seq: 1,
                reset_seq: 1,
                min_log_seq: 1,
                keys: NoHashMap::default(),
                log: VecDeque::new(),
                queued_bytes: 0,
                based_bytes: 0,
            }),
        }
    }
}

pub(crate) struct KeyedJournal {
    pub(crate) seq: u64,
    pub(crate) reset_seq: u64,
    pub(crate) min_log_seq: u64,
    pub(crate) keys: NoHashMap<u32, WholeJournal>,
    pub(crate) log: VecDeque<(u64, u32)>,
    pub(crate) queued_bytes: usize,
    pub(crate) based_bytes: usize,
}

impl KeyedJournal {
    fn collapse_at(&mut self, seq: u64) {
        self.keys.clear();
        self.log.clear();
        self.queued_bytes = 0;
        self.based_bytes = 0;
        self.min_log_seq = seq;
        if self.keys.capacity() > KEPT_KEYS {
            self.keys = NoHashMap::default();
        }
        if self.log.capacity() > KEPT_KEYS {
            self.log = VecDeque::new();
        }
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
    pub(crate) takes: usize,
    pub(crate) controls: usize,
    pub(crate) bytes: usize,
}

impl TakeJournal {
    fn clear_queue(&mut self) {
        self.queue.clear();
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
    Whole(u64),
    Keyed(KeyedCursor),
    Takes(TakeCursor),
}

#[derive(Default)]
pub(crate) struct KeyedCursor {
    /// Latest log sequence collected into `pending` (or synced via reset).
    pub(crate) seq: u64,
    /// Keys waiting to be sent one per turn: `(key, from_seq, force_snapshot)`.
    pub(crate) pending: VecDeque<(u32, u64, bool)>,
    /// Keys already sent at a sequence `> self.seq`, so deltas included in that
    /// snapshot are never applied a second time.
    pub(crate) sent_at: NoHashMap<u32, u64>,
    pub(crate) pending_set: NoHashSet<u32>,
}

impl KeyedCursor {
    /// Shrinks backing stores once drained if a state previously had very many keys.
    pub(crate) fn maybe_release(&mut self) {
        if self.pending.is_empty() {
            if self.pending.capacity() > KEPT_KEYS {
                self.pending = VecDeque::new();
            }
            if self.pending_set.capacity() > KEPT_KEYS {
                self.pending_set = NoHashSet::default();
            }
        }
        if self.sent_at.is_empty() && self.sent_at.capacity() > KEPT_KEYS {
            self.sent_at = NoHashMap::default();
        }
    }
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
            Kind::Snapshot | Kind::Whole => Self::Whole(0),
            Kind::Keyed => Self::Keyed(KeyedCursor::default()),
            Kind::Takes => Self::Takes(TakeCursor::default()),
        }
    }

    /// Whether this cursor has pending work relative to `slot`.
    #[inline]
    pub(crate) fn is_dirty(&self, slot: &StateSlot) -> bool {
        let head = slot.seq();
        match self {
            Self::Whole(seq) => *seq != head,
            Self::Keyed(k) => !k.pending.is_empty() || k.seq != head,
            Self::Takes(t) => !t.cached.is_empty() || t.seq != head,
        }
    }
}
