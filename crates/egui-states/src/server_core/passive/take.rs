//! How a passive connection's task takes one unit of a mirrored state from its
//! shared [`StateSlot`] using its private [`Cursor`].
//!
//! All storage lock acquisitions are **non-blocking** (`try_read` / `try_lock`)
//! so a contended state never blocks the shared passive runtime worker thread
//! or stalls other states/viewers. When a lock is busy, [`Turn::blocked`] is
//! set and the caller schedules a per-state retry.

use std::sync::atomic::Ordering;

use bytes::Bytes;

use crate::hashing::NoHashSet;
use crate::server_core::passive::slot::{
    Cursor, Patch, Position, SlotInner, StateSlot, TakeRecord, assert_no_slot_lock, lock_slot,
};
use crate::server_core::passive::{Log, TakeControl, Update, share};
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

/// A consistent view of one storage version. The payload may be cheap
/// references that are serialized after dropping the read lock.
pub(crate) struct Capture<T> {
    pub content: T,
    pub full: bool,
    pub front: usize,
    pub end: usize,
}

impl<T> Capture<T> {
    pub fn snapshot(content: T) -> Self {
        Self {
            content,
            full: true,
            front: 0,
            end: 0,
        }
    }

    /// Changes on top of the viewer's version.
    pub fn changes(content: T) -> Self {
        Self {
            full: false,
            ..Self::snapshot(content)
        }
    }

    fn patch(
        self,
        pos: Position,
        seq: u64,
        encode: impl FnOnce(T) -> Result<Messages, ()>,
    ) -> Result<Patch, ()> {
        Ok(Patch {
            // Recovery for a lagging viewer must never make a current
            // viewer download a complete state. Only producer-published
            // replacements are independent of the source position.
            from: Some(pos),
            to: Position {
                seq,
                front: self.front,
                end: self.end,
            },
            bytes: share(encode(self.content)?),
        })
    }
}

pub(crate) fn take_whole_captured<G, C>(
    slot: &StateSlot,
    cursor: &mut Cursor,
    lock: impl FnOnce() -> Option<G>,
    capture: impl FnOnce(&G, Position) -> Result<Capture<C>, ()>,
    encode: impl FnOnce(C) -> Result<Messages, ()>,
    out: &mut Turn,
) -> Result<bool, ()> {
    let (Cursor::Whole(pos), SlotInner::Snapshot(state)) = (cursor, &slot.inner) else {
        return Err(());
    };
    let head = slot.seq();
    if pos.seq == head {
        return Ok(false);
    }
    if let Some(patch) = lock_slot(&state.cache)
        .as_ref()
        .filter(|p| p.applies(*pos, head))
    {
        out.update(&patch.bytes);
        *pos = patch.to;
        return Ok(false);
    }
    let Some(storage) = out.storage(lock) else {
        return Ok(true);
    };
    let seq = slot.capture();
    let captured = capture(&storage, *pos)?;
    drop(storage);
    out.snapshots += usize::from(captured.full);
    let patch = captured.patch(*pos, seq, encode)?;
    out.update(&patch.bytes);
    *pos = patch.to;
    // A replacement may have been published while encoding. Never evict it.
    let mut cache = lock_slot(&state.cache);
    if slot.seq() == seq && cache.as_ref().is_none_or(|old| patch.preferred_to(old)) {
        *cache = Some(patch);
    }
    Ok(false)
}

/// Serves the keys that changed since the viewer's version, one per call. A
/// viewer that cannot follow the log compares all keys with its own baselines,
/// so no removal is ever lost. A recreated key has a new base.
#[allow(clippy::too_many_arguments)]
pub(crate) fn take_keyed<G>(
    slot: &StateSlot,
    cursor: &mut Cursor,
    lock: impl FnOnce() -> Option<G>,
    changes: impl FnOnce(&G) -> &Log<u32>,
    keys: impl FnOnce(&G) -> Vec<u32>,
    version: impl Fn(&G, u32) -> Option<u64>,
    reset: impl FnOnce() -> Result<Messages, ()>,
    capture: impl FnOnce(&G, u32, Position) -> Result<Capture<Messages>, ()>,
    out: &mut Turn,
) -> Result<bool, ()> {
    let (Cursor::Keyed(k), SlotInner::Keyed(state)) = (cursor, &slot.inner) else {
        return Err(());
    };
    if k.pending.is_empty() && k.seq == slot.seq() {
        return Ok(false);
    }
    let Some(storage) = out.storage(lock) else {
        return Ok(true);
    };
    let head = slot.capture();
    if k.seq == 0 || k.seq < state.reset.load(Ordering::Acquire) {
        k.known = Default::default();
        k.pending = keys(&storage).into();
        k.seq = head;
        drop(storage);
        out.snapshot(reset()?);
        return Ok(!k.pending.is_empty());
    }
    if k.pending.is_empty() {
        if let Some(changed) = changes(&storage).after(k.seq) {
            // Each key once: one that changes all the time would otherwise
            // take the turns of the others again and again.
            let mut seen = NoHashSet::default();
            k.pending
                .extend(changed.copied().filter(|&key| seen.insert(key)));
        } else {
            k.pending.extend(
                k.known
                    .keys()
                    .copied()
                    .filter(|&key| version(&storage, key).is_none()),
            );
            k.pending.extend(keys(&storage).into_iter().filter(|&key| {
                k.known
                    .get(&key)
                    .is_none_or(|pos| Some(pos.seq) != version(&storage, key))
            }));
        }
        k.seq = head;
    }
    while let Some(key) = k.pending.pop_front() {
        let pos = k.known.get(&key).copied().unwrap_or_default();
        let Some(seq) = version(&storage, key) else {
            if k.known.remove(&key).is_none() {
                continue;
            }
            out.update(&share(capture(&storage, key, pos)?.content));
            break;
        };
        // Taken since the change that put it here.
        if pos.seq == seq {
            continue;
        }
        if let Some(patch) = lock_slot(&state.cache)
            .entries
            .get(&key)
            .filter(|p| p.applies(pos, seq))
        {
            out.update(&patch.bytes);
            k.known.insert(key, patch.to);
        } else {
            let captured = capture(&storage, key, pos)?;
            out.snapshots += usize::from(captured.full);
            let patch = captured.patch(pos, seq, Ok)?;
            out.update(&patch.bytes);
            k.known.insert(key, patch.to);
            lock_slot(&state.cache).insert(key, patch);
        }
        break;
    }
    if k.pending.is_empty()
        && k.known.is_empty()
        && (k.pending.capacity() > 256 || k.known.capacity() > 256)
    {
        k.pending = Default::default();
        k.known = Default::default();
    }
    Ok(!k.pending.is_empty() || k.seq != head)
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
            // A control may have been evicted while we acquired storage.
            // Restart before sending any key from the invalidated round.
            if tc.seq < j.round_seq {
                return Ok(true);
            }
            loop {
                let Some(k) = tc.cached.pop_front() else {
                    break None;
                };
                let superseded = j.cached.get(&k).is_some_and(|&seq| seq > tc.cached_seq)
                    || j.after(tc.cached_seq).any(|(_, r)| match r {
                        TakeRecord::Take { key, .. } => *key == k,
                        TakeRecord::Control {
                            control: TakeControl::Remove(key),
                            ..
                        } => *key == k,
                        TakeRecord::Control {
                            control: TakeControl::Reset,
                            ..
                        } => true,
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
        // A producer can have invalidated this round since the first check.
        if tc.seq < j.round_seq {
            return Ok(true);
        }
        let recovery = j.recovery.range((tc.seq + 1)..).next();
        let mut last_seq = tc.seq;
        let mut remaining = false;
        let mut took_one = false;
        for (s, r) in j.after(tc.seq) {
            if took_one && !all {
                remaining = true;
                break;
            }
            if recovery.is_some_and(|(seq, _)| seq < s) {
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
        if !remaining && let Some((&seq, &key)) = recovery {
            // Recover only this viewer's missing key under the storage lock
            // on the next turn. Recheck for a superseding change then.
            tc.cached.push_back(key);
            tc.cached_seq = seq;
            last_seq = seq;
            remaining = true;
        }
        tc.seq = if remaining { last_seq } else { j.seq };
        remaining
    };
    for u in &items {
        out.update(u);
    }
    Ok(more)
}
