//! What each passive client still has to receive.
//!
//! A passive connection keeps one [`Entry`] per state that it receives. An
//! entry records what the connection is owed: the whole state (a flag that
//! asks for a snapshot), or for a keyed state the keys to resend. The
//! producers of a state mark the entries of every passive connection through
//! the state's [`Mirror`], and the connection's thread takes the entries
//! with [`PassiveSync::take`], which builds the messages from the storage.
//! A flag costs no memory while it waits, and the snapshot is always the
//! newest content.
//!
//! # Lock order
//!
//! ```text
//! state storage lock  ->  Hub::conns (read)  ->  entry mutex
//! ```
//!
//! - A producer marks the entries while it holds its state's storage lock,
//!   right after storing its change, and takes no other lock while it marks.
//! - A passive thread takes a state's storage lock (for reading) and then
//!   that state's entry. It never holds an entry or the hub's lock while it
//!   takes a storage lock, and never holds any lock across an `.await`.
//!   Debug builds assert the first rule.
//! - A connection joins and leaves under the hub's write lock, with no other
//!   lock held.
//! - Passive code never takes a scheduler lock, so a passive client never
//!   waits for the acknowledgements of the active client.
//!
//! The entry mutex is a leaf: nothing is locked while it is held.
//!
//! Marking under the storage lock is what keeps the order within a state:
//! a snapshot reads the storage and clears the entry under that lock, so a
//! change is either in the snapshot or marked after it, never both and
//! never neither.

pub(crate) mod frames;
pub(crate) mod serve;
#[cfg(any(test, feature = "bench"))]
pub(crate) mod stats;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use parking_lot::{Mutex, MutexGuard, RwLock};
use tokio::sync::Notify;

use crate::event::Event;
use crate::hashing::NoHashSet;
use crate::protocol::close::Close;
use crate::server_core::admission::ClientInfo;
use crate::server_core::transfer::Messages;

/// Keys a keyed entry may track beyond twice the keys of its state before
/// it is reset to [`Keyed::all`]: a sliding window of keys would otherwise
/// leave a slow passive one key to resend for every key ever set.
pub(crate) const KEY_SLACK: usize = 16;

/// How the thread of a passive connection serves a state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// Value, static, vec and map: all of them in every turn.
    Small,
    /// Images, data and data takes: one unit per turn.
    Bulk,
    /// A bulk state created with low priority.
    LowBulk,
}

/// The shape of a state's entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The state is sent as a whole.
    Whole,
    /// The state is sent as a reset followed by its keys, one per turn.
    Keyed,
}

/// What a passive connection still has to receive of one state.
pub(crate) enum Entry {
    Whole(Whole),
    Keyed(Keyed),
}

/// The entry of a state sent as a whole.
pub(crate) struct Whole {
    /// The connection needs the state's current content.
    full: bool,
}

/// The entry of a keyed state.
pub(crate) struct Keyed {
    /// The connection needs a reset followed by every present key.
    all: bool,
    /// The keys whose current content, or removal, the connection needs.
    flagged: NoHashSet<u32>,
    /// `flagged`, in the order the keys are served.
    order: VecDeque<u32>,
}

impl Entry {
    /// An entry that asks for everything: a new connection starts with it.
    fn new(kind: Kind) -> Self {
        match kind {
            Kind::Whole => Self::Whole(Whole { full: true }),
            Kind::Keyed => Self::Keyed(Keyed {
                all: true,
                flagged: NoHashSet::default(),
                order: VecDeque::new(),
            }),
        }
    }

    /// Whether the connection is owed anything of the state.
    pub(crate) fn has_work(&self) -> bool {
        match self {
            Self::Whole(whole) => whole.full,
            Self::Keyed(keyed) => keyed.all || !keyed.order.is_empty(),
        }
    }

    /// Asks for the whole state: its content, or for a keyed state a reset
    /// and every present key.
    fn flag(&mut self) {
        match self {
            Self::Whole(whole) => whole.full = true,
            Self::Keyed(keyed) => {
                keyed.all = true;
                keyed.flagged.clear();
                keyed.order.clear();
            }
        }
    }

    /// Asks for the current content of `key`, or its removal, in a state
    /// that now holds `keys` keys. While the whole state is owed, the key is
    /// part of it already. An entry that would track clearly more keys than
    /// the state holds asks for the whole state instead.
    fn flag_key(&mut self, key: u32, keys: usize) {
        let Self::Keyed(keyed) = self else {
            self.flag();
            return;
        };
        if keyed.all || !keyed.flagged.insert(key) {
            return;
        }
        keyed.order.push_back(key);
        if keyed.flagged.len() > 2 * keys + KEY_SLACK {
            self.flag();
        }
    }

    #[cfg(test)]
    pub(crate) fn is_full(&self) -> bool {
        match self {
            Self::Whole(whole) => whole.full,
            Self::Keyed(keyed) => keyed.all,
        }
    }

    /// The keys owed, in the order they are served.
    #[cfg(test)]
    pub(crate) fn flagged_keys(&self) -> Vec<u32> {
        match self {
            Self::Whole(_) => Vec::new(),
            Self::Keyed(keyed) => keyed.order.iter().copied().collect(),
        }
    }
}

#[cfg(debug_assertions)]
thread_local! {
    /// The entry mutexes this thread holds.
    static ENTRY_LOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Fails in debug builds when the thread holds an entry mutex: a storage
/// lock taken then could wait for a producer that waits for the entry.
#[inline]
pub(crate) fn assert_no_entry_lock() {
    #[cfg(debug_assertions)]
    ENTRY_LOCKS.with(|locks| {
        assert_eq!(
            locks.get(),
            0,
            "a storage lock was taken while an entry mutex is held"
        )
    });
}

/// One state's entry of a passive connection.
pub(crate) struct EntryCell(Mutex<Entry>);

/// A locked entry; in debug builds the thread counts it.
pub(crate) struct EntryGuard<'a>(MutexGuard<'a, Entry>);

impl EntryCell {
    fn new(kind: Kind) -> Self {
        Self(Mutex::new(Entry::new(kind)))
    }

    pub(crate) fn lock(&self) -> EntryGuard<'_> {
        let guard = self.0.lock();
        #[cfg(debug_assertions)]
        ENTRY_LOCKS.with(|locks| locks.set(locks.get() + 1));
        EntryGuard(guard)
    }
}

impl Drop for EntryGuard<'_> {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        ENTRY_LOCKS.with(|locks| locks.set(locks.get() - 1));
    }
}

impl std::ops::Deref for EntryGuard<'_> {
    type Target = Entry;

    fn deref(&self) -> &Entry {
        &self.0
    }
}

impl std::ops::DerefMut for EntryGuard<'_> {
    fn deref_mut(&mut self) -> &mut Entry {
        &mut self.0
    }
}

/// A mirrored state with how it is served.
pub(crate) type Mirrored = (Arc<dyn PassiveSync>, Class);

/// A mirrored state: how a passive connection takes what it is owed.
pub(crate) trait PassiveSync: Send + Sync {
    /// The shape of the state's entry.
    fn kind(&self) -> Kind;

    /// Takes one unit of what `entry` asks for and appends its messages to
    /// `out`. Returns whether the entry still asks for more.
    ///
    /// A unit is the whole state, or for a keyed state the reset or one key.
    /// It is built under the state's storage lock, which keeps producers out
    /// while the entry is cleared, so a change is either in the messages or
    /// marked afterwards.
    fn take(&self, entry: &EntryCell, out: &mut Vec<(Bytes, bool)>) -> Result<bool, ()>;
}

/// Appends `messages` to `out` as they go on the wire.
fn push(out: &mut Vec<(Bytes, bool)>, messages: Messages) {
    out.extend(
        messages
            .into_iter()
            .map(|(message, single)| (message.into_bytes(), single)),
    );
}

/// [`PassiveSync::take`] of a state sent as a whole: when the entry asks
/// for it, `build` makes the snapshot of the storage `lock` locks.
pub(crate) fn take_whole<G>(
    entry: &EntryCell,
    lock: impl FnOnce() -> G,
    build: impl FnOnce(&G) -> Result<Messages, ()>,
    out: &mut Vec<(Bytes, bool)>,
) -> Result<bool, ()> {
    if !entry.lock().has_work() {
        return Ok(false);
    }
    assert_no_entry_lock();
    let storage = lock();
    {
        let mut entry = entry.lock();
        let Entry::Whole(whole) = &mut *entry else {
            return Err(());
        };
        if !std::mem::take(&mut whole.full) {
            return Ok(false);
        }
    }
    // The entry is released before the copy: producers of every state lock
    // entries, while this storage lock only keeps out this state's.
    push(out, build(&storage)?);
    Ok(false)
}

/// [`PassiveSync::take`] of a keyed state. When the entry asks for the
/// whole state, the unit is the `reset` alone, and every key present then,
/// in the order `keys` gives, is owed afterwards; otherwise it is the next
/// owed key, whose messages `key` builds: its content, or its removal when
/// it is gone.
pub(crate) fn take_keyed<G>(
    entry: &EntryCell,
    lock: impl FnOnce() -> G,
    keys: impl FnOnce(&G) -> Vec<u32>,
    reset: impl FnOnce() -> Result<Messages, ()>,
    key: impl FnOnce(&G, u32) -> Result<Messages, ()>,
    out: &mut Vec<(Bytes, bool)>,
) -> Result<bool, ()> {
    if !entry.lock().has_work() {
        return Ok(false);
    }
    assert_no_entry_lock();
    let storage = lock();
    let mut guard = entry.lock();
    let Entry::Keyed(keyed) = &mut *guard else {
        return Err(());
    };
    if keyed.all {
        keyed.all = false;
        for key in keys(&storage) {
            keyed.flagged.insert(key);
            keyed.order.push_back(key);
        }
        let more = guard.has_work();
        drop(guard);
        push(out, reset()?);
        return Ok(more);
    }
    let Some(next) = keyed.order.pop_front() else {
        return Ok(false);
    };
    keyed.flagged.remove(&next);
    let more = guard.has_work();
    drop(guard);
    push(out, key(&storage, next)?);
    Ok(more)
}

/// One passive connection: its entries and how its thread is controlled.
pub(crate) struct PassiveConn {
    info: ClientInfo,
    /// By mirror index.
    entries: Box<[EntryCell]>,
    /// One bit per mirror index: the entry may have work.
    dirty: Box<[AtomicU64]>,
    /// Wakes the connection's thread when an entry gets work.
    wake: Notify,
    /// The shortest repaint delay asked for since the thread last sent one.
    repaint: Mutex<Option<f32>>,
    /// Ends the connection: set by the server, or by the connection's reader
    /// when the client left.
    pub(crate) stop: Event,
    /// Why the server ends the connection; its close frame carries it.
    close: Mutex<Option<Close>>,
    /// Set once the thread has ended and the connection left the hub.
    pub(crate) done: Event,
    /// Set by the run loop once it queued `on_connect`, or if it unwinds
    /// before that; the thread waits for it before it can queue
    /// `on_disconnect`.
    pub(crate) admitted: Event,
    /// Whether `on_connect` was queued, so `on_disconnect` must be.
    pub(crate) announced: AtomicBool,
    /// The kinds of dropped client writes already logged as a warning.
    warned: AtomicU32,
}

impl PassiveConn {
    /// A connection owed everything of every state of `kinds`.
    fn new(info: ClientInfo, kinds: impl ExactSizeIterator<Item = Kind>) -> Self {
        let count = kinds.len();
        let entries = kinds.map(EntryCell::new).collect::<Box<_>>();
        let dirty = (0..count.div_ceil(64))
            .map(|word| {
                let bits = (count - word * 64).min(64);
                AtomicU64::new(if bits == 64 {
                    u64::MAX
                } else {
                    (1 << bits) - 1
                })
            })
            .collect();
        Self {
            info,
            entries,
            dirty,
            wake: Notify::new(),
            repaint: Mutex::new(None),
            stop: Event::new(),
            close: Mutex::new(None),
            done: Event::new(),
            admitted: Event::new(),
            announced: AtomicBool::new(false),
            warned: AtomicU32::new(0),
        }
    }

    /// The client of the connection.
    pub(crate) fn info(&self) -> &ClientInfo {
        &self.info
    }

    /// Ends the connection with `close`, unless a reason is stored already.
    pub(crate) fn close(&self, close: Close) {
        self.close.lock().get_or_insert(close);
        self.stop.set();
    }

    /// The reason the server ends the connection with, if it gave one.
    pub(crate) fn take_close(&self) -> Option<Close> {
        self.close.lock().take()
    }

    /// Asks the client to repaint after `duration` seconds; of several
    /// requests the shortest wins.
    fn repaint(&self, duration: f32) {
        {
            let mut repaint = self.repaint.lock();
            *repaint = Some(repaint.map_or(duration, |pending| pending.min(duration)));
        }
        self.wake.notify_one();
    }

    /// Takes the pending repaint request.
    pub(crate) fn take_repaint(&self) -> Option<f32> {
        self.repaint.lock().take()
    }

    /// Whether a repaint request is pending.
    pub(crate) fn has_repaint(&self) -> bool {
        self.repaint.lock().is_some()
    }

    /// Records that a client write of `kind` was dropped; returns whether it
    /// is the first of its kind on this connection.
    pub(crate) fn first_dropped(&self, kind: u32) -> bool {
        let bit = 1 << kind;
        self.warned.fetch_or(bit, Ordering::Relaxed) & bit == 0
    }

    /// Whether any entry may have work.
    pub(crate) fn any_dirty(&self) -> bool {
        self.dirty
            .iter()
            .any(|word| word.load(Ordering::Acquire) != 0)
    }

    /// The entry of the state with mirror index `index`.
    pub(crate) fn entry(&self, index: usize) -> &EntryCell {
        &self.entries[index]
    }

    /// The number of entries.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Applies `mark` to the entry of `index` and, when it gave the entry
    /// work, sets its dirty bit and wakes the thread.
    fn mark(&self, index: u32, mark: &impl Fn(&mut Entry)) {
        let Some(cell) = self.entries.get(index as usize) else {
            return;
        };
        let mut entry = cell.lock();
        let had_work = entry.has_work();
        mark(&mut entry);
        let has_work = entry.has_work();
        drop(entry);
        // An entry that had work is owed to the thread already: its bit is
        // set, or the thread cleared it and is taking the entry now.
        if has_work && !had_work {
            self.set_dirty(index as usize);
        }
    }

    /// Sets the dirty bit of `index`; wakes the thread if it was clear.
    pub(crate) fn set_dirty(&self, index: usize) {
        let bit = 1 << (index % 64);
        if self.dirty[index / 64].fetch_or(bit, Ordering::AcqRel) & bit == 0 {
            self.wake.notify_one();
        }
    }

    /// Clears the dirty bit of `index`; returns whether it was set. The
    /// thread clears it before it takes the entry, so a change made while it
    /// works sets it again.
    pub(crate) fn clear_dirty(&self, index: usize) -> bool {
        let bit = 1 << (index % 64);
        self.dirty[index / 64].fetch_and(!bit, Ordering::AcqRel) & bit != 0
    }

    /// Whether the dirty bit of `index` is set.
    pub(crate) fn is_dirty(&self, index: usize) -> bool {
        let bit = 1 << (index % 64);
        self.dirty[index / 64].load(Ordering::Acquire) & bit != 0
    }

    /// Completes once an entry got work since the last wake.
    pub(crate) async fn woken(&self) {
        self.wake.notified().await;
    }
}

/// The passive connections of a server and the states they mirror.
#[derive(Default)]
pub(crate) struct Hub {
    /// The number of connections in `conns`; producers read it first.
    count: AtomicUsize,
    /// In the order they joined.
    conns: RwLock<Vec<Arc<PassiveConn>>>,
    /// The mirrored states by mirror index, with their class.
    states: OnceLock<Box<[Mirrored]>>,
    /// What the connections did.
    #[cfg(any(test, feature = "bench"))]
    pub(crate) stats: stats::PassiveStats,
}

impl Hub {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Installs the mirrored states, by mirror index. Only the first call
    /// counts: the states are fixed once the server is finalized.
    pub(crate) fn install(&self, states: Vec<Mirrored>) {
        let _ = self.states.set(states.into_boxed_slice());
    }

    /// The mirrored states by mirror index, with their class.
    pub(crate) fn states(&self) -> &[Mirrored] {
        self.states.get().map_or(&[], |states| states)
    }

    /// Registers a new connection of `info`, owed everything of every
    /// state.
    pub(crate) fn join(&self, info: ClientInfo) -> Arc<PassiveConn> {
        let conn = Arc::new(PassiveConn::new(
            info,
            self.states().iter().map(|(state, _)| state.kind()),
        ));
        let mut conns = self.conns.write();
        conns.push(conn.clone());
        self.count.store(conns.len(), Ordering::Release);
        conn
    }

    /// The clients of the registered connections, in the order they joined.
    pub(crate) fn infos(&self) -> Vec<ClientInfo> {
        self.conns
            .read()
            .iter()
            .map(|conn| conn.info.clone())
            .collect()
    }

    /// Ends every connection with `close`; a connection keeps a reason it
    /// was given before.
    pub(crate) fn close_all(&self, close: Close) {
        for conn in self.conns.read().iter() {
            conn.close(close.clone());
        }
    }

    /// Ends the connection numbered `serial` with `close`; returns whether
    /// it was registered.
    pub(crate) fn close_one(&self, serial: u64, close: Close) -> bool {
        let conns = self.conns.read();
        let Some(conn) = conns.iter().find(|conn| conn.info.serial() == serial) else {
            return false;
        };
        conn.close(close);
        true
    }

    /// Asks every connection's client to repaint after `duration` seconds.
    pub(crate) fn repaint(&self, duration: f32) {
        for conn in self.conns.read().iter() {
            conn.repaint(duration);
        }
    }

    /// Removes `conn`; producers stop marking it.
    pub(crate) fn leave(&self, conn: &Arc<PassiveConn>) {
        let mut conns = self.conns.write();
        conns.retain(|joined| !Arc::ptr_eq(joined, conn));
        self.count.store(conns.len(), Ordering::Release);
    }

    /// The number of registered connections.
    pub(crate) fn count(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    /// Applies `mark` to the entry of `index` of every connection.
    fn mark(&self, index: u32, mark: impl Fn(&mut Entry)) {
        // Read under the producer's storage lock, which orders it after a
        // join whose first snapshot of this state was taken before the
        // producer stored; see the module docs.
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        for conn in self.conns.read().iter() {
            conn.mark(index, &mark);
        }
    }
}

/// A state's link to the passive connections: its producers report every
/// change through it, while they hold the state's storage lock.
///
/// Without a hub, a server that admits no passive clients, every call is a
/// branch that does nothing.
#[derive(Clone, Default)]
pub(crate) struct Mirror {
    /// The state's entry in every connection.
    index: u32,
    hub: Option<Arc<Hub>>,
}

impl Mirror {
    /// The mirror of the state at `index`, or one that does nothing without
    /// a hub.
    pub(crate) fn new(index: u32, hub: Option<Arc<Hub>>) -> Self {
        Self { index, hub }
    }

    /// The state changed as a whole: every connection needs its content.
    /// For a keyed state it is a reset, after which every connection needs
    /// a reset and every present key.
    #[inline]
    pub(crate) fn full(&self) {
        if let Some(hub) = &self.hub {
            hub.mark(self.index, Entry::flag);
        }
    }

    /// Every key of a keyed state changed, as by a reset; the same as
    /// [`Self::full`].
    #[inline]
    pub(crate) fn full_all_keys(&self) {
        self.full();
    }

    /// `key` of a keyed state that now holds `keys` keys changed or was
    /// removed: every connection needs its content or its removal.
    #[inline]
    pub(crate) fn full_key(&self, key: u32, keys: usize) {
        if let Some(hub) = &self.hub {
            hub.mark(self.index, |entry| entry.flag_key(key, keys));
        }
    }
}

#[cfg(test)]
mod tests;
