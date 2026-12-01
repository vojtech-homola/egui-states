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
//!
//! The wait for a storage lock gives up once the connection is stopped, and
//! the unit stays owed. A reader of the storage, such as a read callback,
//! may hold it while a producer waits behind it, and this thread behind the
//! producer; if that reader stops the server, the stop joins this thread.

use std::time::Duration;

use bytes::Bytes;

use crate::event::Event;
use crate::server_core::passive::entry::{Entry, Whole};
use crate::server_core::passive::{EntryCell, Update, assert_no_entry_lock};
use crate::server_core::transfer::Messages;

/// How long a passive thread waits for a storage lock before it checks
/// whether its connection was stopped.
const LOCK_STEP: Duration = Duration::from_millis(10);

/// The messages of one turn of a passive connection.
#[derive(Default)]
pub(crate) struct Turn {
    /// Each message with whether it goes in a frame of its own.
    pub(crate) messages: Vec<(Bytes, bool)>,
    /// The units built from a state's storage.
    pub(crate) snapshots: usize,
    /// The stop request of the connection; a wait for a storage lock gives
    /// up once it is set. Without it the wait does not end.
    pub(crate) stop: Option<Event>,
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

    /// Locks a state's storage with `lock`, which tries for at most the
    /// time it is given; `None` once the connection is stopped.
    fn storage<G>(&self, mut lock: impl FnMut(Duration) -> Option<G>) -> Option<G> {
        loop {
            if let Some(guard) = lock(LOCK_STEP) {
                return Some(guard);
            }
            if self.stop.as_ref().is_some_and(Event::is_set) {
                return None;
            }
        }
    }
}

/// [`PassiveSync::take`](super::PassiveSync::take) of a state sent as a
/// whole: its base and queue, or when it is flagged the snapshot `build`
/// makes of the storage `lock` locks. Returns that the entry is still owed
/// when the connection was stopped while it waited for the storage.
pub(crate) fn take_whole<G>(
    entry: &EntryCell,
    lock: impl FnMut(Duration) -> Option<G>,
    build: impl FnOnce(&G) -> Result<Messages, ()>,
    out: &mut Turn,
) -> Result<bool, ()> {
    take_whole_captured(entry, lock, build, |messages| messages, out)
}

/// Like [`take_whole`], for a state whose content `capture` takes out of
/// the storage cheaply, such as a value's `Bytes`: only the capture runs
/// under the storage lock, and `build` makes the snapshot of it after the
/// lock is released, so the producers of the state wait for the clone, not
/// for the encoding.
pub(crate) fn take_whole_captured<G, C>(
    entry: &EntryCell,
    lock: impl FnMut(Duration) -> Option<G>,
    capture: impl FnOnce(&G) -> C,
    build: impl FnOnce(C) -> Result<Messages, ()>,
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
    let Some(storage) = out.storage(lock) else {
        return Ok(true);
    };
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
    let captured = capture(&storage);
    drop(storage);
    out.snapshot(build(captured)?);
    Ok(false)
}

/// [`PassiveSync::take`](super::PassiveSync::take) of a keyed state. When
/// the entry asks for the whole state, the unit is the `reset` alone, and
/// every key present then, in the order `keys` gives, is owed afterwards;
/// otherwise it is the next owed key: its base and queue, or when it is
/// flagged the messages `key` builds, its content or its removal.
pub(crate) fn take_keyed<G>(
    entry: &EntryCell,
    lock: impl FnMut(Duration) -> Option<G>,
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
    let Some(storage) = out.storage(lock) else {
        return Ok(true);
    };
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
    lock: impl FnMut(Duration) -> Option<S>,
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
    let Some(cache) = out.storage(lock) else {
        return Ok(true);
    };
    let full = match &*entry.lock() {
        Entry::Takes(takes) => takes.full,
        _ => return Err(()),
    };
    if full {
        // Built with the entry released. The producers of a cached take
        // state flag and queue under the cache lock held here, so the entry
        // asks for this round until it is started below; a value take keeps
        // no cache, and a take it queues meanwhile comes before the round's
        // start, which drops it as it drops every earlier uncached take.
        let (messages, keys) = round(&cache)?;
        let mut guard = entry.lock();
        let Entry::Takes(takes) = &mut *guard else {
            return Err(());
        };
        takes.start_round(keys);
        let more = guard.has_work();
        drop(guard);
        out.snapshot(messages);
        return Ok(more);
    }
    let mut guard = entry.lock();
    let Entry::Takes(takes) = &mut *guard else {
        return Err(());
    };
    if takes.full {
        // Flagged since it was read: the next turn starts the round.
        return Ok(true);
    }
    let next = takes.next_cached();
    let more = guard.has_work();
    drop(guard);
    if let Some(index) = next {
        out.snapshot(key(&cache, index)?);
    }
    Ok(more)
}
