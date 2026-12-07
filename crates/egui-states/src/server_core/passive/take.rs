//! How a passive connection's task takes one unit of a mirrored state from its
//! shared [`StateSlot`] using its private [`Cursor`].
//!
//! All storage lock acquisitions are **non-blocking** (`try_read` / `try_lock`)
//! so a contended state never blocks the shared passive runtime worker thread
//! or stalls other states/viewers. When a lock is busy, [`Turn::blocked`] is
//! set and the caller schedules a per-state retry.

use std::sync::atomic::Ordering;

use bytes::Bytes;

use crate::server_core::passive::slot::{
    Cursor, KEPT_KEYS, SlotInner, StateSlot, TakeRecord, WholeJournal, assert_no_slot_lock,
    lock_slot,
};
use crate::server_core::passive::{TakeControl, Update, share, update_len};
use crate::server_core::transfer::Messages;

/// The messages of one turn of a passive connection.
#[derive(Default)]
pub(crate) struct Turn {
    /// Each message with whether it goes in a frame of its own.
    pub(crate) messages: Vec<(Bytes, bool)>,
    /// The units built from a state's storage.
    pub(crate) snapshots: usize,
    /// Set when the last `take` call could not acquire a storage lock without
    /// waiting.
    pub(crate) blocked: bool,
}

impl Turn {
    /// Appends messages built from a state's storage.
    pub(crate) fn snapshot(&mut self, messages: Messages) {
        self.snapshots += 1;
        self.messages.extend(
            messages
                .into_iter()
                .map(|(message, single)| (message.into_bytes(), single)),
        );
    }

    /// Appends a shared encoding.
    pub(crate) fn update(&mut self, update: &Update) {
        self.messages.extend(update.iter().cloned());
    }

    /// Tries to lock a state's storage without blocking. Sets `self.blocked`
    /// when the lock is busy.
    fn storage<G>(&mut self, lock: impl FnOnce() -> Option<G>) -> Option<G> {
        assert_no_slot_lock();
        let guard = lock();
        if guard.is_none() {
            self.blocked = true;
        }
        guard
    }
}

/// [`PassiveSync::take`](super::PassiveSync::take) of a state sent as a whole.
pub(crate) fn take_whole<G>(
    slot: &StateSlot,
    cursor: &mut Cursor,
    lock: impl FnOnce() -> Option<G>,
    build: impl FnOnce(&G) -> Result<Messages, ()>,
    out: &mut Turn,
) -> Result<bool, ()> {
    take_whole_captured(slot, cursor, lock, build, |messages| messages, out)
}

/// Like [`take_whole`], capturing content cheaply under the storage lock and
/// encoding after releasing it. Caches the encoded snapshot in `slot` so
/// sibling passive viewers reuse the same `Arc` without touching storage.
pub(crate) fn take_whole_captured<G, C>(
    slot: &StateSlot,
    cursor: &mut Cursor,
    lock: impl FnOnce() -> Option<G>,
    capture: impl FnOnce(&G) -> C,
    build: impl FnOnce(C) -> Result<Messages, ()>,
    out: &mut Turn,
) -> Result<bool, ()> {
    let Cursor::Whole(pos) = cursor else {
        return Err(());
    };
    let head = slot.seq();
    if *pos == head {
        return Ok(false);
    }

    match &slot.inner {
        SlotInner::Snapshot(snap_slot) => {
            // Fast path: reuse cached encoded snapshot if it is at least as new as `head`.
            if let Some((cached_seq, ref cached)) = *lock_slot(&snap_slot.cache)
                && cached_seq >= head
            {
                out.update(cached);
                *pos = cached_seq;
                return Ok(false);
            }
            let Some(storage) = out.storage(lock) else {
                return Ok(true);
            };
            let snap_seq = slot.seq();
            if let Some((cached_seq, ref cached)) = *lock_slot(&snap_slot.cache)
                && cached_seq == snap_seq
            {
                drop(storage);
                out.update(cached);
                *pos = cached_seq;
                return Ok(false);
            }
            let captured = capture(&storage);
            drop(storage);
            let update = share(build(captured)?);
            {
                let mut cache = lock_slot(&snap_slot.cache);
                if cache.as_ref().is_none_or(|(s, _)| snap_seq > *s) {
                    *cache = Some((snap_seq, update.clone()));
                }
            }
            out.snapshots += 1;
            out.update(&update);
            *pos = snap_seq;
            Ok(false)
        }
        SlotInner::Whole(whole_slot) => {
            // Fast path: read from shared journal without touching storage.
            {
                let j = lock_slot(&whole_slot.journal);
                if !whole_slot.item_burst.load(Ordering::Acquire) {
                    if let Some((updates, new_seq)) = j.try_read(*pos) {
                        drop(j);
                        whole_slot
                            .last_read_seq
                            .fetch_max(new_seq, Ordering::Release);
                        for u in &updates {
                            out.update(u);
                        }
                        *pos = new_seq;
                        return Ok(false);
                    }
                } else if let Some(base) = &j.base
                    && j.base_seq == head
                {
                    let base = base.clone();
                    drop(j);
                    whole_slot.last_read_seq.fetch_max(head, Ordering::Release);
                    out.update(&base);
                    *pos = head;
                    return Ok(false);
                }
            }

            // Snapshot path: acquire storage read lock without blocking.
            let Some(storage) = out.storage(lock) else {
                return Ok(true);
            };
            let snap_seq = slot.seq();
            {
                let j = lock_slot(&whole_slot.journal);
                if !whole_slot.item_burst.load(Ordering::Acquire) {
                    if let Some((updates, new_seq)) = j.try_read(*pos) {
                        drop(j);
                        drop(storage);
                        whole_slot
                            .last_read_seq
                            .fetch_max(new_seq, Ordering::Release);
                        for u in &updates {
                            out.update(u);
                        }
                        *pos = new_seq;
                        return Ok(false);
                    }
                } else if let Some(base) = &j.base
                    && j.base_seq == snap_seq
                {
                    let base = base.clone();
                    drop(j);
                    drop(storage);
                    whole_slot
                        .last_read_seq
                        .fetch_max(snap_seq, Ordering::Release);
                    out.update(&base);
                    *pos = snap_seq;
                    return Ok(false);
                }
            }
            let captured = capture(&storage);
            drop(storage);
            let snap = share(build(captured)?);
            {
                let mut j = lock_slot(&whole_slot.journal);
                if j.seq < snap_seq {
                    j.seq = snap_seq;
                }
                if whole_slot.item_burst.load(Ordering::Acquire) {
                    if snap_seq >= j.base_seq {
                        j.base = Some(snap.clone());
                        j.base_seq = snap_seq;
                        j.base_bytes = update_len(&snap);
                        j.base_contiguous = true;
                        j.updates.clear();
                        j.updates_bytes = 0;
                        j.updates_prev_seq = snap_seq;
                    }
                    if slot.seq() == snap_seq {
                        whole_slot.item_burst.store(false, Ordering::Release);
                    }
                } else {
                    j.cache_snapshot(snap_seq, &snap);
                }
                whole_slot
                    .last_read_seq
                    .fetch_max(snap_seq, Ordering::Release);
            }
            out.snapshots += 1;
            out.update(&snap);
            *pos = snap_seq;
            Ok(false)
        }
        _ => Err(()),
    }
}

/// [`PassiveSync::take`](super::PassiveSync::take) of a keyed state.
pub(crate) fn take_keyed<G>(
    slot: &StateSlot,
    cursor: &mut Cursor,
    lock: impl FnOnce() -> Option<G>,
    keys: impl FnOnce(&G) -> Vec<u32>,
    reset: impl FnOnce() -> Result<Messages, ()>,
    key_fn: impl FnOnce(&G, u32) -> Result<Messages, ()>,
    out: &mut Turn,
) -> Result<bool, ()> {
    let Cursor::Keyed(kc) = cursor else {
        return Err(());
    };
    let SlotInner::Keyed(keyed_slot) = &slot.inner else {
        return Err(());
    };

    // If a full reset (or collapse) occurred after our last collected sequence,
    // discard any remaining pending keys and start over with a reset.
    let reset_needed = {
        let j = lock_slot(&keyed_slot.journal);
        kc.seq == 0 || kc.seq < j.reset_seq || (kc.pending.is_empty() && kc.seq < j.min_log_seq)
    };
    if reset_needed {
        let Some(storage) = out.storage(lock) else {
            return Ok(true);
        };
        let snap_seq = slot.seq();
        let present = keys(&storage);
        drop(storage);
        kc.pending.clear();
        kc.pending_set.clear();
        kc.sent_at.clear();
        kc.seq = snap_seq;
        for k in present {
            kc.pending.push_back((k, 0, true));
            kc.pending_set.insert(k);
        }
        out.snapshot(reset()?);
        return Ok(!kc.pending.is_empty());
    }

    if kc.pending.is_empty() {
        let head = slot.seq();
        if kc.seq == head {
            kc.maybe_release();
            return Ok(false);
        }
        let j = lock_slot(&keyed_slot.journal);
        if kc.seq < j.reset_seq || kc.seq < j.min_log_seq {
            drop(j);
            let Some(storage) = out.storage(lock) else {
                return Ok(true);
            };
            let snap_seq = slot.seq();
            let present = keys(&storage);
            drop(storage);
            kc.pending.clear();
            kc.pending_set.clear();
            kc.sent_at.clear();
            kc.seq = snap_seq;
            for k in present {
                kc.pending.push_back((k, 0, true));
                kc.pending_set.insert(k);
            }
            out.snapshot(reset()?);
            return Ok(!kc.pending.is_empty());
        }
        let from = kc.seq;
        for &(s, k) in &j.log {
            if s <= from {
                continue;
            }
            if kc.sent_at.get(&k).is_some_and(|&already| s <= already) {
                continue;
            }
            if kc.pending_set.insert(k) {
                let key_from = kc.sent_at.get(&k).copied().unwrap_or(from);
                kc.pending.push_back((k, key_from, false));
            }
        }
        kc.seq = j.seq;
        kc.sent_at.retain(|_, &mut s| s > kc.seq);
    }

    let Some((index, from_seq, force_snap)) = kc.pending.pop_front() else {
        kc.maybe_release();
        return Ok(false);
    };
    kc.pending_set.remove(&index);

    // Fast path from this key's shared journal.
    let lookup_from = if force_snap { 0 } else { from_seq };
    let fast = {
        let j = lock_slot(&keyed_slot.journal);
        j.keys.get(&index).and_then(|kj| kj.try_read(lookup_from))
    };
    if let Some((updates, new_seq)) = fast {
        for u in &updates {
            out.update(u);
        }
        if new_seq > kc.seq {
            kc.sent_at.insert(index, new_seq);
        }
        let more = !kc.pending.is_empty() || kc.seq != slot.seq();
        if kc.pending.is_empty() {
            kc.maybe_release();
        }
        return Ok(more);
    }

    // Snapshot key under storage read lock without blocking.
    let Some(storage) = out.storage(lock) else {
        kc.pending.push_front((index, from_seq, force_snap));
        kc.pending_set.insert(index);
        return Ok(true);
    };
    let snap_seq = slot.seq();
    let messages = key_fn(&storage, index)?;
    drop(storage);
    let snap = share(messages);
    {
        let mut j = lock_slot(&keyed_slot.journal);
        if let Some(kj) = j.keys.get_mut(&index) {
            let before = kj.base_bytes;
            kj.cache_snapshot(snap_seq, &snap);
            let after = kj.base_bytes;
            j.based_bytes = j.based_bytes - before + after;
        } else if j.seq <= snap_seq && j.keys.len() < KEPT_KEYS {
            let mut kj = WholeJournal::at(snap_seq);
            kj.cache_snapshot(snap_seq, &snap);
            j.based_bytes += kj.base_bytes;
            j.keys.insert(index, kj);
        }
    }
    if snap_seq > kc.seq {
        kc.sent_at.insert(index, snap_seq);
    }
    out.snapshots += 1;
    out.update(&snap);
    let more = !kc.pending.is_empty() || kc.seq != slot.seq();
    if kc.pending.is_empty() {
        kc.maybe_release();
    }
    Ok(more)
}

/// [`PassiveSync::take`](super::PassiveSync::take) of a take state.
pub(crate) fn take_takes<S>(
    slot: &StateSlot,
    cursor: &mut Cursor,
    lock: impl FnOnce() -> Option<S>,
    round: impl FnOnce(&S) -> Result<(Messages, Vec<u32>), ()>,
    key_fn: impl FnOnce(&S, u32) -> Result<Messages, ()>,
    all: bool,
    out: &mut Turn,
) -> Result<bool, ()> {
    let Cursor::Takes(tc) = cursor else {
        return Err(());
    };
    let SlotInner::Takes(take_slot) = &slot.inner else {
        return Err(());
    };

    let need_round = {
        let j = lock_slot(&take_slot.journal);
        tc.seq == 0 || tc.seq < j.round_seq
    };

    if need_round {
        let Some(cache) = out.storage(lock) else {
            return Ok(true);
        };
        let snap_seq = slot.seq();
        let (messages, keys) = round(&cache)?;
        drop(cache);
        tc.seq = snap_seq;
        tc.cached_seq = snap_seq;
        tc.cached.clear();
        for k in keys {
            tc.cached.push_back(k);
        }
        out.snapshot(messages);
        return Ok(!tc.cached.is_empty());
    }

    if !tc.cached.is_empty() {
        let Some(cache) = out.storage(lock) else {
            return Ok(true);
        };
        let next_key = {
            let j = lock_slot(&take_slot.journal);
            loop {
                let Some(k) = tc.cached.pop_front() else {
                    break None;
                };
                let superseded = j.queue.iter().any(|(s, r)| {
                    *s > tc.cached_seq
                        && match r {
                            TakeRecord::Take { key, .. } => *key == k,
                            TakeRecord::Control {
                                control: TakeControl::Remove(key),
                                ..
                            } => *key == k,
                            TakeRecord::Control {
                                control: TakeControl::Reset,
                                ..
                            } => true,
                        }
                });
                if !superseded {
                    break Some(k);
                }
            }
        };
        if let Some(k) = next_key {
            let messages = key_fn(&cache, k)?;
            drop(cache);
            out.snapshot(messages);
            return Ok(!tc.cached.is_empty() || tc.seq != slot.seq());
        }
        drop(cache);
    }

    let head = slot.seq();
    if tc.seq == head {
        return Ok(false);
    }

    let mut items = Vec::new();
    let more = {
        let j = lock_slot(&take_slot.journal);
        let mut last_seq = tc.seq;
        let mut remaining = false;
        let mut took_one = false;
        for (s, r) in &j.queue {
            if *s <= tc.seq {
                continue;
            }
            if took_one && !all {
                remaining = true;
                break;
            }
            match r {
                TakeRecord::Control { update, .. } => {
                    items.push(update.clone());
                    last_seq = *s;
                }
                TakeRecord::Take { update, .. } => {
                    items.push(update.clone());
                    last_seq = *s;
                    took_one = true;
                }
            }
        }
        tc.seq = if remaining { last_seq } else { j.seq };
        remaining
    };
    for u in &items {
        out.update(u);
    }
    Ok(more)
}
