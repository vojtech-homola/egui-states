//! How a passive connection's thread takes one unit of an entry.
//!
//! A base, a queue, queued takes and controls are moved out under the entry
//! lock alone. Only a flagged unit (a snapshot, a reset of a keyed state, a
//! flagged key, a pending cached key) needs the storage: the entry is then
//! released, the storage locked for reading, the entry locked again and
//! re-read (a base may have arrived meanwhile and is taken instead), its
//! flag cleared, and the entry released again before the snapshot is built
//! under the storage lock. The entry mutex, which every producer of every
//! state touches, is never held during a copy.

use bytes::Bytes;

use crate::server_core::passive::entry::{Entry, Whole};
use crate::server_core::passive::{EntryCell, Update, assert_no_entry_lock};
use crate::server_core::transfer::Messages;

/// The messages of one turn of a passive connection.
#[derive(Default)]
pub(crate) struct Turn {
    /// Each message with whether it goes in a frame of its own.
    pub(crate) messages: Vec<(Bytes, bool)>,
    /// The units built from a state's storage.
    pub(crate) snapshots: usize,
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
}

/// [`PassiveSync::take`](super::PassiveSync::take) of a state sent as a
/// whole: its base and queue, or when it is flagged the snapshot `build`
/// makes of the storage `lock` locks.
pub(crate) fn take_whole<G>(
    entry: &EntryCell,
    lock: impl FnOnce() -> G,
    build: impl FnOnce(&G) -> Result<Messages, ()>,
    out: &mut Turn,
) -> Result<bool, ()> {
    {
        let mut guard = entry.lock();
        let Entry::Whole(whole) = &mut *guard else {
            return Err(());
        };
        if !whole.full {
            let queued = whole.take_queued().collect::<Vec<_>>();
            drop(guard);
            queued.iter().for_each(|update| out.update(update));
            return Ok(false);
        }
    }
    assert_no_entry_lock();
    let storage = lock();
    {
        let mut guard = entry.lock();
        let Entry::Whole(whole) = &mut *guard else {
            return Err(());
        };
        if !std::mem::take(&mut whole.full) {
            let queued = whole.take_queued().collect::<Vec<_>>();
            drop(guard);
            drop(storage);
            queued.iter().for_each(|update| out.update(update));
            return Ok(false);
        }
    }
    // The entry is released before the copy: producers of every state lock
    // entries, while this storage lock only keeps out this state's.
    out.snapshot(build(&storage)?);
    Ok(false)
}

/// [`PassiveSync::take`](super::PassiveSync::take) of a keyed state. When
/// the entry asks for the whole state, the unit is the `reset` alone, and
/// every key present then, in the order `keys` gives, is owed afterwards;
/// otherwise it is the next owed key: its base and queue, or when it is
/// flagged the messages `key` builds, its content or its removal.
pub(crate) fn take_keyed<G>(
    entry: &EntryCell,
    lock: impl FnOnce() -> G,
    keys: impl FnOnce(&G) -> Vec<u32>,
    reset: impl FnOnce() -> Result<Messages, ()>,
    key: impl FnOnce(&G, u32) -> Result<Messages, ()>,
    out: &mut Turn,
) -> Result<bool, ()> {
    {
        let mut guard = entry.lock();
        let Entry::Keyed(keyed) = &mut *guard else {
            return Err(());
        };
        if !keyed.all {
            let Some((index, mut whole)) = keyed.pop() else {
                return Ok(false);
            };
            if whole.full {
                // Built under the storage lock below.
                keyed.push_front(index, whole);
            } else {
                let more = guard.has_work();
                drop(guard);
                whole.take_queued().for_each(|update| out.update(&update));
                return Ok(more);
            }
        }
    }
    assert_no_entry_lock();
    let storage = lock();
    let mut guard = entry.lock();
    let Entry::Keyed(keyed) = &mut *guard else {
        return Err(());
    };
    if keyed.all {
        keyed.all = false;
        for index in keys(&storage) {
            keyed.keys.insert(index, Whole::flagged());
            keyed.order.push_back(index);
        }
        let more = guard.has_work();
        drop(guard);
        out.snapshot(reset()?);
        return Ok(more);
    }
    let Some((index, mut whole)) = keyed.pop() else {
        return Ok(false);
    };
    let more = guard.has_work();
    drop(guard);
    if whole.full {
        out.snapshot(key(&storage, index)?);
    } else {
        drop(storage);
        whole.take_queued().for_each(|update| out.update(&update));
    }
    Ok(more)
}

/// [`PassiveSync::take`](super::PassiveSync::take) of a take state: the
/// snapshot of a new round, otherwise one pending cached key, otherwise all
/// leading controls of the queue and the take that follows them (every
/// queued item with `all`, for a small state). `round` builds the messages
/// of a new round from the cache `lock` locks and gives the cached keys owed
/// after them; `key` builds a cached key, nothing when it is no longer
/// cached.
pub(crate) fn take_takes<S>(
    entry: &EntryCell,
    lock: impl FnOnce() -> S,
    round: impl FnOnce(&S) -> Result<(Messages, Vec<u32>), ()>,
    key: impl FnOnce(&S, u32) -> Result<Messages, ()>,
    all: bool,
    out: &mut Turn,
) -> Result<bool, ()> {
    {
        let mut guard = entry.lock();
        let Entry::Takes(takes) = &mut *guard else {
            return Err(());
        };
        if !takes.full && takes.owed.is_empty() {
            let items = takes.drain(all);
            let more = guard.has_work();
            drop(guard);
            items.iter().for_each(|update| out.update(update));
            return Ok(more);
        }
    }
    assert_no_entry_lock();
    let cache = lock();
    let mut guard = entry.lock();
    let Entry::Takes(takes) = &mut *guard else {
        return Err(());
    };
    if takes.full {
        let (messages, keys) = round(&cache)?;
        takes.start_round(keys);
        let more = guard.has_work();
        drop(guard);
        out.snapshot(messages);
        return Ok(more);
    }
    let next = takes.next_cached();
    let more = guard.has_work();
    drop(guard);
    if let Some(index) = next {
        out.snapshot(key(&cache, index)?);
    }
    Ok(more)
}
