//! What each passive client still has to receive.
//!
//! A passive connection keeps one [`Entry`] per state that it receives. An
//! entry records what the connection is owed:
//!
//! - a state sent as a whole: a flag that asks for a snapshot, or a shared
//!   encoding of the whole content (a *base*, from a set) followed by
//!   partial updates, oldest first;
//! - a keyed state: a flag that asks for a reset and every key, or per key
//!   the same as a whole state;
//! - a take state: a flag that asks for a new round (the cache), or the
//!   takes and the removals and resets applied since, in order.
//!
//! The producers of a state mark the entries of every passive connection
//! through the state's [`Mirror`] while they hold the state's storage lock.
//! A producer that sees a passive connection registered encodes its change
//! once, before any lock, as an [`Update`] whose bytes the active client's
//! queue and every entry share; without one it passes `None`, which flags
//! the entry. The connection's thread takes the entries with
//! [`PassiveSync::take`]: a base and its updates are moved out, a flag is
//! built from the storage. A queue that would hold more than the state is
//! worth gives way to the flag, so a slow passive costs at most a few times
//! the state's size, and its snapshot is always the newest content.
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

pub(crate) mod entry;
pub(crate) mod frames;
pub(crate) mod serve;
#[cfg(any(test, feature = "bench"))]
pub(crate) mod stats;
pub(crate) mod take;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use bytes::Bytes;
use parking_lot::{Mutex, MutexGuard, RwLock};
use tokio::sync::Notify;

use crate::event::Event;
use crate::protocol::FastVec;
use crate::protocol::close::Close;
use crate::server_core::admission::ClientInfo;
use crate::server_core::net::sender::SenderData;
use crate::server_core::signals::{Hold, Outstanding};
use crate::server_core::transfer::Messages;

pub(crate) use entry::{Entry, Fallback, KeyChange, KeyedSize, Kind, TakeControl, sized};
pub(crate) use take::{Turn, take_keyed, take_takes, take_whole, take_whole_captured};

/// Keys a keyed entry may track beyond twice the keys of its state before
/// it is reset to asking for every key: a sliding window of keys would
/// otherwise leave a slow passive one key to resend for every key ever set.
pub(crate) const KEY_SLACK: usize = 16;

/// Updates a state's entry, or a key's, may queue before it asks for a
/// snapshot instead.
pub(crate) const UPDATE_QUEUE_LIMIT: usize = 32;

/// Item changes of a `VecState` or `MapState` an entry may queue before it
/// asks for a snapshot instead. A collection's snapshot is built from a
/// small state and merges any number of changes, so a burst falls back
/// early, after which further changes cost the producer nothing for that
/// passive client until it took the snapshot; a change now and then is
/// queued.
pub(crate) const ITEM_QUEUE_LIMIT: usize = 4;

/// The smallest size the byte rules count a state as: below it a snapshot is
/// cheap anyway, and a small state can still queue its updates.
pub(crate) const QUEUE_BYTES_FLOOR: usize = 64 * 1024;

/// Takes a take state's entry may queue; the oldest is dropped beyond it.
pub(crate) const TAKE_QUEUE_LEN: usize = 16;

/// Bytes of takes a take state's entry may queue; the oldest are dropped
/// beyond it, but the newest take is always kept.
pub(crate) const TAKE_QUEUE_BYTES: usize = 64 << 20;

/// Removals and resets a take state's entry may queue before it starts a
/// new round instead. Only a slow or stalled passive client reaches it: the
/// thread sends all leading controls whenever it serves the entry.
pub(crate) const TAKE_CONTROL_LIMIT: usize = 4096;

/// Error reports of one passive client that may wait in the callback queue,
/// for a callback or, without one, for the log consumer; later ones are
/// dropped. A viewer that reports faster than they are handled must not
/// grow the server's memory or hold up the active client's callbacks.
pub(crate) const MAX_WAITING_REPORTS: usize = 16;

/// Bytes of error reports of one passive client that may wait in the
/// callback queue; a report that does not fit is dropped.
pub(crate) const MAX_WAITING_REPORT_BYTES: usize = 256 * 1024;

/// Error reports of all passive clients of a server, connected or gone,
/// that may wait in the callback queue. A report must fit this and its
/// client's own bound: a report outlives its connection, so viewers that
/// reconnect must not each bring a fresh budget.
pub(crate) const MAX_ALL_WAITING_REPORTS: usize = 4 * MAX_WAITING_REPORTS;

/// Bytes of error reports of all passive clients of a server that may wait
/// in the callback queue.
pub(crate) const MAX_ALL_WAITING_REPORT_BYTES: usize = 4 * MAX_WAITING_REPORT_BYTES;

/// A pause a test arms in a producer, between its check whether a passive
/// connection is registered and its storage lock: the encoding gap.
#[cfg(test)]
pub(crate) use crate::test_support::Pause as GapHook;

/// How the thread of a passive connection serves a state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// Value, value take, static, vec and map: all of them in every turn.
    Small,
    /// Images, data and data takes: one unit per turn.
    Bulk,
    /// A bulk state created with low priority.
    LowBulk,
}

/// The messages of one change, encoded once and shared by the active
/// client's queue and every passive entry; each with whether it goes in a
/// frame of its own.
pub(crate) type Update = Arc<[(Bytes, bool)]>;

/// The bytes of `update`.
pub(crate) fn update_len(update: &Update) -> usize {
    update.iter().map(|(message, _)| message.len()).sum()
}

/// Freezes `messages` into an [`Update`].
pub(crate) fn share(messages: Messages) -> Update {
    messages
        .into_iter()
        .map(|(message, single)| (message.into_bytes(), single))
        .collect()
}

/// Freezes the parts of a split image update once: passive clients get all
/// parts as one [`Update`], one change, and the active client gets the same
/// bytes part by part, one per acknowledgement.
pub(crate) fn share_parts(parts: VecDeque<Messages>) -> (Update, VecDeque<Messages>) {
    let parts = parts.into_iter().map(share).collect::<Vec<_>>();
    let all = parts.iter().flat_map(|part| part.iter().cloned()).collect();
    (all, parts.iter().map(active_messages).collect())
}

/// The message of an item change of a collection, built under its lock.
pub(crate) struct Item {
    /// Built when the active client is connected or a passive client is
    /// registered.
    pub(crate) message: Option<FastVec<32>>,
    /// Whether the active client was connected when it was built.
    pub(crate) connected: bool,
}

/// A copy of an item change's message for the passive clients. The active
/// client keeps the original, so its queue holds what it holds without
/// passive clients; an item message is small, and copied once for all of
/// them, only when one of them queues it.
pub(crate) fn copy_item(message: &FastVec<32>) -> Update {
    Arc::new([(Bytes::copy_from_slice(message.as_slice()), false)])
}

/// The messages of `update` for the active client's queue: the same bytes.
pub(crate) fn active_messages(update: &Update) -> Messages {
    update
        .iter()
        .map(|(message, single)| (SenderData::Shared(message.clone()), *single))
        .collect()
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
pub(crate) struct EntryCell {
    entry: Mutex<Entry>,
    /// Whether the entry waits for a snapshot of the whole state
    /// ([`Entry::is_full`]), readable without its lock. It is stored while
    /// the entry is still locked, whenever a guard is released. The flag is
    /// only ever cleared, and of a state whose producers mark under a
    /// storage lock also only set, under that storage lock, so a producer
    /// that holds it reads the entry's current flag.
    full: AtomicBool,
}

/// A locked entry; in debug builds the thread counts it.
pub(crate) struct EntryGuard<'a> {
    entry: MutexGuard<'a, Entry>,
    full: &'a AtomicBool,
}

impl EntryCell {
    fn new(kind: Kind) -> Self {
        let entry = Entry::new(kind);
        Self {
            full: AtomicBool::new(entry.is_full()),
            entry: Mutex::new(entry),
        }
    }

    pub(crate) fn lock(&self) -> EntryGuard<'_> {
        let entry = self.entry.lock();
        #[cfg(debug_assertions)]
        ENTRY_LOCKS.with(|locks| locks.set(locks.get() + 1));
        EntryGuard {
            entry,
            full: &self.full,
        }
    }

    /// Whether the entry waits for a snapshot of the whole state, read
    /// without its lock; see [`Self::full`].
    #[inline]
    fn is_full(&self) -> bool {
        self.full.load(Ordering::Relaxed)
    }
}

impl Drop for EntryGuard<'_> {
    fn drop(&mut self) {
        // Before the mutex is released: the field is dropped after this.
        self.full.store(self.entry.is_full(), Ordering::Relaxed);
        #[cfg(debug_assertions)]
        ENTRY_LOCKS.with(|locks| locks.set(locks.get() - 1));
    }
}

impl std::ops::Deref for EntryGuard<'_> {
    type Target = Entry;

    fn deref(&self) -> &Entry {
        &self.entry
    }
}

impl std::ops::DerefMut for EntryGuard<'_> {
    fn deref_mut(&mut self) -> &mut Entry {
        &mut self.entry
    }
}

/// A mirrored state with how it is served.
pub(crate) type Mirrored = (Arc<dyn PassiveSync>, Class);

/// A mirrored state as the hub keeps it.
///
/// The hub refers to its states weakly: every state holds the hub through
/// its [`Mirror`], so a strong reference back would keep the states, and
/// what they hold, alive after their server is dropped. The server owns
/// them; a passive thread only runs while the server does.
pub(crate) struct Installed {
    state: Weak<dyn PassiveSync>,
    /// How the passive threads serve it.
    pub(crate) class: Class,
    /// The shape of its entries.
    kind: Kind,
}

impl Installed {
    /// The state, unless it was dropped with its server.
    pub(crate) fn state(&self) -> Option<Arc<dyn PassiveSync>> {
        self.state.upgrade()
    }
}

/// A mirrored state: how a passive connection takes what it is owed.
pub(crate) trait PassiveSync: Send + Sync {
    /// The shape of the state's entry.
    fn kind(&self) -> Kind;

    /// Takes one unit of what `entry` asks for and appends its messages to
    /// `out`. Returns whether the entry still asks for more.
    ///
    /// A unit is a base with the updates queued after it, a snapshot, the
    /// reset or one key of a keyed state, or one item of a take state. A
    /// snapshot is built under the state's storage lock, which keeps
    /// producers out while the entry is cleared, so a change is either in
    /// the messages or marked afterwards.
    fn take(&self, entry: &EntryCell, out: &mut Turn) -> Result<bool, ()>;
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
    /// Dropped client writes of a kind already logged: counted, and
    /// reported once when the connection ends.
    dropped: AtomicU64,
    /// The client's error reports waiting in the callback queue.
    reports: Arc<Outstanding>,
    /// The error reports of all passive clients waiting there; the hub's.
    all_reports: Arc<Outstanding>,
    /// Error reports dropped because too many were waiting.
    dropped_reports: AtomicU64,
}

impl PassiveConn {
    /// A connection owed everything of every state of `kinds`.
    fn new(
        info: ClientInfo,
        kinds: impl ExactSizeIterator<Item = Kind>,
        all_reports: Arc<Outstanding>,
    ) -> Self {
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
            dropped: AtomicU64::new(0),
            reports: Arc::default(),
            all_reports,
            dropped_reports: AtomicU64::new(0),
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
    /// is the first of its kind on this connection. Later ones are counted.
    pub(crate) fn first_dropped(&self, kind: u32) -> bool {
        let bit = 1 << kind;
        let first = self.warned.fetch_or(bit, Ordering::Relaxed) & bit == 0;
        if !first {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        first
    }

    /// The dropped client writes that were not the first of their kind.
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Reserves room in the callback queue for an error report of `bytes`
    /// of the client, within the client's bound and the bound of all
    /// passive clients. `Err` tells whether it is the first report dropped
    /// on this connection; every dropped one is counted.
    pub(crate) fn reserve_report(&self, bytes: usize) -> Result<Hold, bool> {
        self.reports
            .reserve(bytes, MAX_WAITING_REPORTS, MAX_WAITING_REPORT_BYTES)
            .and_then(|hold| {
                let all = self.all_reports.reserve(
                    bytes,
                    MAX_ALL_WAITING_REPORTS,
                    MAX_ALL_WAITING_REPORT_BYTES,
                )?;
                Some(hold.and(all))
            })
            .ok_or_else(|| self.dropped_reports.fetch_add(1, Ordering::Relaxed) == 0)
    }

    /// The error reports dropped because too many were waiting.
    pub(crate) fn dropped_reports(&self) -> u64 {
        self.dropped_reports.load(Ordering::Relaxed)
    }

    /// The error reports waiting in the callback queue.
    #[cfg(test)]
    pub(crate) fn waiting_reports(&self) -> usize {
        self.reports.count()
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
    /// work, sets its dirty bit and wakes the thread. Returns why the entry
    /// fell back to a snapshot, if it did, and the bytes it holds.
    ///
    /// With `skip_full`, `mark` changes nothing on an entry that waits for a
    /// snapshot of the whole state, so such an entry is left alone without
    /// its lock: it holds nothing, and it is owed to the thread already.
    fn mark(
        &self,
        index: u32,
        mark: &impl Fn(&mut Entry) -> Option<Fallback>,
        skip_full: bool,
    ) -> (Option<Fallback>, usize) {
        let Some(cell) = self.entries.get(index as usize) else {
            return (None, 0);
        };
        if skip_full && cell.is_full() {
            return (None, 0);
        }
        let mut entry = cell.lock();
        let had_work = entry.has_work();
        let fallback = mark(&mut entry);
        let has_work = entry.has_work();
        let pending = entry.pending();
        drop(entry);
        // An entry that had work is owed to the thread already: its bit is
        // set, or the thread cleared it and is taking the entry now.
        if has_work && !had_work {
            self.set_dirty(index as usize);
        }
        (fallback, pending)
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
    states: OnceLock<Box<[Installed]>>,
    /// The error reports of all connections, present and past, waiting
    /// in the callback queue.
    reports: Arc<Outstanding>,
    /// What the connections did.
    #[cfg(any(test, feature = "bench"))]
    pub(crate) stats: stats::PassiveStats,
}

impl Hub {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Installs the mirrored states, by mirror index; the caller keeps
    /// them alive. Only the first call counts: the states are fixed once
    /// the server is finalized.
    pub(crate) fn install(&self, states: &[Mirrored]) {
        let installed = states
            .iter()
            .map(|(state, class)| Installed {
                state: Arc::downgrade(state),
                class: *class,
                kind: state.kind(),
            })
            .collect();
        let _ = self.states.set(installed);
    }

    /// The mirrored states by mirror index, with their class.
    pub(crate) fn states(&self) -> &[Installed] {
        self.states.get().map_or(&[], |states| states)
    }

    /// Registers a new connection of `info`, owed everything of every
    /// state.
    pub(crate) fn join(&self, info: ClientInfo) -> Arc<PassiveConn> {
        let conn = Arc::new(PassiveConn::new(
            info,
            self.states().iter().map(|state| state.kind),
            self.reports.clone(),
        ));
        let mut conns = self.conns.write();
        conns.push(conn.clone());
        self.count.store(conns.len(), Ordering::Release);
        conn
    }

    /// The error reports of all connections waiting in the callback queue,
    /// and their bytes.
    #[cfg(test)]
    pub(crate) fn waiting_reports(&self) -> (usize, usize) {
        (self.reports.count(), self.reports.bytes())
    }

    /// The registered connections, in the order they joined.
    #[cfg(test)]
    pub(crate) fn conns(&self) -> Vec<Arc<PassiveConn>> {
        self.conns.read().clone()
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
        self.leave_then(conn, || {});
    }

    /// Like [`Self::leave`], and runs `then` before the run loop can admit
    /// a connection into the room this one leaves: `join` waits for it.
    /// `then` must take no lock of the hub and run no code of the
    /// application, which may ask the hub for its clients.
    pub(crate) fn leave_then(&self, conn: &Arc<PassiveConn>, then: impl FnOnce()) {
        let mut conns = self.conns.write();
        conns.retain(|joined| !Arc::ptr_eq(joined, conn));
        self.count.store(conns.len(), Ordering::Release);
        then();
    }

    /// The number of registered connections.
    pub(crate) fn count(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    /// Queues an item change of the collection at `index` on every
    /// connection whose entry does not wait for a snapshot anyway; `build`
    /// encodes the change for them, once, and only when there is such a
    /// connection.
    fn mark_item(&self, index: u32, build: impl FnOnce() -> Option<Update>, full_size: usize) {
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut build = Some(build);
        let mut update = None;
        for conn in self.conns.read().iter() {
            if conn
                .entries
                .get(index as usize)
                .is_none_or(EntryCell::is_full)
            {
                continue;
            }
            let update: &Option<Update> =
                update.get_or_insert_with(|| build.take().and_then(|build| build()));
            let (fallback, pending) =
                conn.mark(index, &|entry| entry.item(update.as_ref(), full_size), true);
            #[cfg(any(test, feature = "bench"))]
            self.stats.marked(fallback, pending);
            #[cfg(not(any(test, feature = "bench")))]
            let _ = (fallback, pending);
        }
    }

    /// Applies `mark` to the entry of `index` of every connection; with
    /// `skip_full` not to an entry that waits for a snapshot, on which it
    /// would change nothing.
    fn mark(&self, index: u32, mark: impl Fn(&mut Entry) -> Option<Fallback>, skip_full: bool) {
        // Read under the producer's storage lock, which orders it after a
        // join whose first snapshot of this state was taken before the
        // producer stored; see the module docs.
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        for conn in self.conns.read().iter() {
            let (fallback, pending) = conn.mark(index, &mark, skip_full);
            #[cfg(any(test, feature = "bench"))]
            self.stats.marked(fallback, pending);
            #[cfg(not(any(test, feature = "bench")))]
            let _ = (fallback, pending);
        }
    }

    /// Whether any passive connection is registered.
    fn wants_encoding(&self) -> bool {
        self.count.load(Ordering::Acquire) > 0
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

    /// Applies `mark` to the state's entry of every connection.
    #[inline]
    fn mark(&self, mark: impl Fn(&mut Entry) -> Option<Fallback>) {
        if let Some(hub) = &self.hub {
            hub.mark(self.index, mark, false);
        }
    }

    /// Like [`Self::mark`], for a mark that changes nothing on an entry
    /// waiting for a snapshot of the whole state: such an entry is skipped
    /// without its lock. Only for a state whose producers mark under a
    /// storage lock, which keeps that flag from changing meanwhile.
    #[inline]
    fn mark_unless_full(&self, mark: impl Fn(&mut Entry) -> Option<Fallback>) {
        if let Some(hub) = &self.hub {
            hub.mark(self.index, mark, true);
        }
    }

    /// Whether the server admits passive clients at all; without them a
    /// producer skips the bookkeeping only marks need.
    #[inline]
    pub(crate) fn exists(&self) -> bool {
        self.hub.is_some()
    }

    /// Whether a passive connection is registered, so a producer encodes its
    /// change for the passive clients before it takes any lock. Read before
    /// the lock it may be stale either way; every mark taking `None` turns
    /// it into a snapshot.
    #[inline]
    pub(crate) fn wants_encoding(&self) -> bool {
        self.hub.as_ref().is_some_and(|hub| hub.wants_encoding())
    }

    /// The state changed as a whole: every connection needs its content.
    /// For a keyed state it is a reset, after which every connection needs
    /// a reset and every present key.
    #[inline]
    pub(crate) fn full(&self) {
        self.mark_unless_full(Entry::flag);
    }

    /// The state was set as a whole; `base` is its shared encoding, `None`
    /// when the producer did not encode it.
    #[inline]
    pub(crate) fn base(&self, base: Option<&Update>) {
        self.mark(|entry| entry.base(base));
    }

    /// A partial change; `full_size` is the state's encoded size after it.
    #[inline]
    pub(crate) fn update(&self, update: Option<&Update>, full_size: usize) {
        self.mark_unless_full(|entry| entry.update(update, full_size));
    }

    /// One item of a collection changed; `build` encodes the change for the
    /// passive clients that would queue it, `None` when it cannot, and
    /// `full_size` is the collection's encoded size after it.
    #[inline]
    pub(crate) fn item(&self, build: impl FnOnce() -> Option<Update>, full_size: usize) {
        if let Some(hub) = &self.hub {
            hub.mark_item(self.index, build, full_size);
        }
    }

    /// Every key of a keyed state changed, as by a reset; the same as
    /// [`Self::full`].
    #[inline]
    pub(crate) fn full_all_keys(&self) {
        self.full();
    }

    /// `key` of a keyed state changed in a way only a snapshot of the key
    /// describes, or was removed.
    #[inline]
    pub(crate) fn full_key(&self, key: u32, size: KeyedSize) {
        self.mark_unless_full(|entry| entry.key(key, KeyChange::Full, size));
    }

    /// `key` of a keyed state was set as a whole.
    #[inline]
    pub(crate) fn base_key(&self, key: u32, base: Option<&Update>, size: KeyedSize) {
        self.mark_unless_full(|entry| entry.key(key, KeyChange::Base(base), size));
    }

    /// A partial change of `key` of a keyed state.
    #[inline]
    pub(crate) fn update_key(&self, key: u32, update: Option<&Update>, size: KeyedSize) {
        self.mark_unless_full(|entry| entry.key(key, KeyChange::Update(update), size));
    }

    /// A take of `key` (0 for a state without keys); `cached` when the
    /// producer also cached it.
    #[inline]
    pub(crate) fn take(&self, key: u32, take: Option<&Update>, cached: bool) {
        self.mark(|entry| entry.take(key, take, cached));
    }

    /// A removal or reset of a take state.
    #[inline]
    pub(crate) fn take_control(&self, control: TakeControl, message: Option<&Update>) {
        self.mark(|entry| entry.take_control(control, message));
    }
}

#[cfg(test)]
mod tests;
