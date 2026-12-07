//! What each passive client receives: O(1) per-state versioned slots and
//! per-connection cursors.
//!
//! Every mirrored state owns one shared [`StateSlot`] inside [`Hub`].
//! Producers report changes through [`Mirror`] while holding the state's
//! storage lock — always O(1) work regardless of how many passive clients are
//! connected, and without locking `Hub::conns`.
//!
//! Each passive connection runs as an async task on the server's dedicated
//! passive Tokio runtime and owns a private `Vec<Cursor>` (no mutexes, no
//! shared mutable state with producers). Snapshots built by one viewer are
//! cached in the state's slot so sibling viewers reuse the same encoded
//! [`Update`] (`Arc<[(Bytes, bool)]>`) without touching storage or re-encoding.
//!
//! # Lock order
//!
//! ```text
//! state storage lock  ->  StateSlot journal mutex
//! ```
//!
//! - A producer marks the state's slot while it holds the state's storage
//!   lock, right after storing its change.
//! - A passive task never holds a slot mutex while trying a storage lock
//!   (enforced in debug builds by [`slot::assert_no_slot_lock`]), and never
//!   holds any lock across an `.await`.
//! - All passive storage lock attempts are non-blocking (`try_read` /
//!   `try_lock`), so a contended state never blocks the shared passive runtime
//!   worker thread or delays other states.

pub(crate) mod frames;
pub(crate) mod serve;
pub(crate) mod slot;
#[cfg(any(test, feature = "bench"))]
pub(crate) mod stats;
pub(crate) mod take;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use bytes::Bytes;
use parking_lot::{Mutex, RwLock};
use tokio::sync::Notify;

use crate::event::Event;
use crate::protocol::FastVec;
use crate::protocol::close::Close;
use crate::server_core::admission::ClientInfo;
use crate::server_core::net::sender::SenderData;
use crate::server_core::signals::{Hold, Outstanding};
use crate::server_core::transfer::Messages;

pub(crate) use slot::{
    Cursor, Fallback, KeyChange, KeyedSize, Kind, StateSlot, TakeControl, sized,
};
pub(crate) use take::{Turn, take_keyed, take_takes, take_whole, take_whole_captured};

/// Keys a keyed journal may track beyond twice the keys of its state before
/// collapsing back to full-reset snapshots.
pub(crate) const KEY_SLACK: usize = 16;

/// Updates a whole or per-key journal may retain before evicting oldest
/// updates and dropping the base.
pub(crate) const UPDATE_QUEUE_LIMIT: usize = 32;

/// Item changes of a `VecState` or `MapState` a journal may retain before
/// entering burst mode (lock-free sequence bumps until the next snapshot).
pub(crate) const ITEM_QUEUE_LIMIT: usize = 4;

/// Minimum byte floor for queue sizing rules.
pub(crate) const QUEUE_BYTES_FLOOR: usize = 64 * 1024;

/// Takes a take journal may retain; the oldest take is dropped beyond it.
pub(crate) const TAKE_QUEUE_LEN: usize = 16;

/// Bytes of takes a take journal may retain; the oldest takes are dropped
/// beyond it while always keeping the newest take.
pub(crate) const TAKE_QUEUE_BYTES: usize = 64 << 20;

/// Removals and resets a take journal may retain before starting a new round.
pub(crate) const TAKE_CONTROL_LIMIT: usize = 4096;

/// Error reports of one passive client that may wait in the callback queue.
pub(crate) const MAX_WAITING_REPORTS: usize = 16;

/// Bytes of error reports of one passive client that may wait in the callback queue.
pub(crate) const MAX_WAITING_REPORT_BYTES: usize = 256 * 1024;

/// Error reports of all passive clients of a server, connected or gone, that
/// may wait in the callback queue.
pub(crate) const MAX_ALL_WAITING_REPORTS: usize = 4 * MAX_WAITING_REPORTS;

/// Bytes of error reports of all passive clients of a server that may wait in
/// the callback queue.
pub(crate) const MAX_ALL_WAITING_REPORT_BYTES: usize = 4 * MAX_WAITING_REPORT_BYTES;

/// A pause a test arms in a producer, between its check whether a passive
/// connection is registered and its storage lock: the encoding gap.
#[cfg(test)]
pub(crate) use crate::test_support::Pause as GapHook;

/// How a passive task schedules a state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// Value, value take, static, vec and map: all dirty ones in every turn.
    Small,
    /// Images, data and data takes: one unit per turn.
    Bulk,
    /// A bulk state created with low priority.
    LowBulk,
}

/// The messages of one change, encoded once and shared by the active
/// client's queue and every passive viewer; each with whether it goes in a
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

/// A copy of an item change's message for the passive journal.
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

/// A mirrored state with how it is served.
pub(crate) type Mirrored = (Arc<dyn PassiveSync>, Class);

/// A mirrored state as the hub keeps it, alongside its shared [`StateSlot`].
pub(crate) struct Installed {
    state: Weak<dyn PassiveSync>,
    /// How passive tasks schedule it.
    pub(crate) class: Class,
    /// The shape of its slot and per-connection cursor.
    pub(crate) kind: Kind,
    /// Shared versioned slot for O(1) producer marks and snapshot caching.
    pub(crate) slot: StateSlot,
}

impl Installed {
    /// The state, unless it was dropped with its server.
    pub(crate) fn state(&self) -> Option<Arc<dyn PassiveSync>> {
        self.state.upgrade()
    }
}

/// A mirrored state: how a passive connection takes what it is owed.
pub(crate) trait PassiveSync: Send + Sync {
    /// The shape of the state's slot.
    fn kind(&self) -> Kind;

    /// Takes one unit of what `cursor` is owed from `slot` (or storage) and
    /// appends its messages to `out`. Returns whether more units remain.
    fn take(&self, slot: &StateSlot, cursor: &mut Cursor, out: &mut Turn) -> Result<bool, ()>;
}

/// One passive connection's control block.
pub(crate) struct PassiveConn {
    info: ClientInfo,
    /// The shortest repaint delay asked for since the task last sent one.
    repaint: Mutex<Option<f32>>,
    /// Ends the connection: set by the server, or by the connection's reader
    /// when the client left.
    pub(crate) stop: Event,
    /// Why the server ends the connection; its close frame carries it.
    close: Mutex<Option<Close>>,
    /// Set once the task has ended and the connection left the hub.
    pub(crate) done: Event,
    /// Set by the run loop once it queued `on_connect`, or if it unwinds
    /// before that; the task waits for it before it can queue `on_disconnect`.
    pub(crate) admitted: Event,
    /// Whether `on_connect` was queued, so `on_disconnect` must be.
    pub(crate) announced: AtomicBool,
    /// The kinds of dropped client writes already logged as a warning.
    warned: AtomicU32,
    /// Dropped client writes of a kind already logged: counted, and reported
    /// once when the connection ends.
    dropped: AtomicU64,
    /// The client's error reports waiting in the callback queue.
    reports: Arc<Outstanding>,
    /// The error reports of all passive clients waiting there; the hub's.
    all_reports: Arc<Outstanding>,
    /// Error reports dropped because too many were waiting.
    dropped_reports: AtomicU64,
}

impl PassiveConn {
    fn new(info: ClientInfo, all_reports: Arc<Outstanding>) -> Self {
        Self {
            info,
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

    fn repaint(&self, duration: f32) {
        let mut repaint = self.repaint.lock();
        *repaint = Some(repaint.map_or(duration, |pending| pending.min(duration)));
    }

    pub(crate) fn take_repaint(&self) -> Option<f32> {
        self.repaint.lock().take()
    }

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

    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Reserves room in the callback queue for an error report of `bytes` of
    /// the client, within the client's bound and the bound of all passive
    /// clients.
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

    pub(crate) fn dropped_reports(&self) -> u64 {
        self.dropped_reports.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn waiting_reports(&self) -> usize {
        self.reports.count()
    }
}

/// The passive connections of a server and the states they mirror.
#[derive(Default)]
pub(crate) struct Hub {
    /// Number of connected passive clients; producers read it first.
    count: AtomicUsize,
    /// Number of passive tasks currently waiting on `wake`.
    pub(crate) waiters: AtomicUsize,
    /// Broadcast wakeup for idle passive tasks.
    pub(crate) wake: Notify,
    /// Connected passive clients, in join order (never locked by producers!).
    conns: RwLock<Vec<Arc<PassiveConn>>>,
    /// Mirrored states and their shared O(1) slots, by mirror index.
    states: OnceLock<Box<[Installed]>>,
    /// Error reports of all connections, present and past, waiting in the
    /// callback queue.
    reports: Arc<Outstanding>,
    /// Counters for tests and benchmarks.
    #[cfg(any(test, feature = "bench"))]
    pub(crate) stats: stats::PassiveStats,
}

impl Hub {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Installs the mirrored states, by mirror index; the caller keeps them
    /// alive. Only the first call counts.
    pub(crate) fn install(&self, states: &[Mirrored]) {
        let installed = states
            .iter()
            .map(|(state, class)| {
                let kind = state.kind();
                Installed {
                    state: Arc::downgrade(state),
                    class: *class,
                    kind,
                    slot: StateSlot::new(kind),
                }
            })
            .collect();
        let _ = self.states.set(installed);
    }

    #[inline]
    pub(crate) fn states(&self) -> &[Installed] {
        self.states.get().map_or(&[], |states| states)
    }

    #[inline]
    fn slot(&self, index: u32) -> Option<&StateSlot> {
        self.states.get()?.get(index as usize).map(|s| &s.slot)
    }

    /// Wakes idle passive tasks, if any are sleeping.
    #[inline]
    fn notify(&self) {
        if self.waiters.load(Ordering::Relaxed) > 0 {
            self.notify_slow();
        }
    }

    #[cold]
    fn notify_slow(&self) {
        if self.waiters.swap(0, Ordering::AcqRel) > 0 {
            self.wake.notify_waiters();
        }
    }

    /// Registers a new passive connection of `info`.
    pub(crate) fn join(&self, info: ClientInfo) -> Arc<PassiveConn> {
        let conn = Arc::new(PassiveConn::new(info, self.reports.clone()));
        let mut conns = self.conns.write();
        conns.push(conn.clone());
        self.count.store(conns.len(), Ordering::Release);
        conn
    }

    #[cfg(test)]
    pub(crate) fn waiting_reports(&self) -> (usize, usize) {
        (self.reports.count(), self.reports.bytes())
    }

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

    /// Ends every connection with `close`; a connection keeps a reason it was
    /// given before.
    pub(crate) fn close_all(&self, close: Close) {
        for conn in self.conns.read().iter() {
            conn.close(close.clone());
        }
    }

    /// Ends the connection numbered `serial` with `close`; returns whether it
    /// was registered.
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
        self.notify_slow();
    }

    /// Removes `conn`.
    #[cfg(test)]
    pub(crate) fn leave(&self, conn: &Arc<PassiveConn>) {
        self.leave_then(conn, || {});
    }

    /// Like [`Self::leave`], and runs `then` before the run loop can admit a
    /// connection into the room this one leaves: `join` waits for it.
    pub(crate) fn leave_then(&self, conn: &Arc<PassiveConn>, then: impl FnOnce()) {
        let mut conns = self.conns.write();
        conns.retain(|joined| !Arc::ptr_eq(joined, conn));
        let len = conns.len();
        self.count.store(len, Ordering::Release);
        then();
        drop(conns);
        if len == 0 {
            for state in self.states() {
                state.slot.clear_cache();
            }
        }
    }

    pub(crate) fn count(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    #[inline]
    fn record_stats(&self, fallback: Option<Fallback>, pending: usize) {
        #[cfg(any(test, feature = "bench"))]
        self.stats.marked(fallback, pending);
        #[cfg(not(any(test, feature = "bench")))]
        let _ = (fallback, pending);
    }

    #[inline]
    fn wants_encoding(&self) -> bool {
        self.count.load(Ordering::Acquire) > 0
    }
}

struct MirrorTarget {
    index: u32,
    hub: Arc<Hub>,
}

/// A state's O(1) link to its shared slot in [`Hub`].
///
/// Only 8 bytes (`Option<Arc<_>>`): in single-client mode it is `None`, so
/// every call is a single predictable branch that does nothing.
#[derive(Clone, Default)]
pub(crate) struct Mirror(Option<Arc<MirrorTarget>>);

impl Mirror {
    /// The mirror of the state at `index`, or one that does nothing without a
    /// hub.
    pub(crate) fn new(index: u32, hub: Option<Arc<Hub>>) -> Self {
        Self(hub.map(|hub| Arc::new(MirrorTarget { index, hub })))
    }

    /// Whether the server admits passive clients at all; without them a
    /// producer skips the bookkeeping only marks need.
    #[inline]
    pub(crate) fn exists(&self) -> bool {
        self.0.is_some()
    }

    /// Whether any passive connection is registered, so a producer encodes its
    /// change once before taking locks.
    #[inline]
    pub(crate) fn wants_encoding(&self) -> bool {
        self.0.as_ref().is_some_and(|t| t.hub.wants_encoding())
    }

    /// The state changed as a whole: every viewer needs its content.
    #[inline]
    pub(crate) fn full(&self) {
        let Some(target) = &self.0 else { return };
        if target.hub.count.load(Ordering::Relaxed) == 0 {
            return;
        }
        if let Some(slot) = target.hub.slot(target.index) {
            let (fb, pending) = slot.mark_full();
            target.hub.record_stats(fb, pending);
            target.hub.notify();
        }
    }

    /// The state was set as a whole; `base` is its shared encoding, `None` on
    /// an encoding gap.
    #[inline]
    pub(crate) fn base(&self, base: Option<&Update>) {
        let Some(target) = &self.0 else { return };
        if target.hub.count.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(slot) = target.hub.slot(target.index) {
            let (fb, pending) = slot.mark_base(base);
            target.hub.record_stats(fb, pending);
            target.hub.notify();
        }
    }

    /// A partial change; `full_size` is the state's encoded size after it.
    #[inline]
    pub(crate) fn update(&self, update: Option<&Update>, full_size: usize) {
        let Some(target) = &self.0 else { return };
        if target.hub.count.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(slot) = target.hub.slot(target.index) {
            let (fb, pending) = slot.mark_update(update, full_size);
            target.hub.record_stats(fb, pending);
            target.hub.notify();
        }
    }

    /// One item of a collection changed; `build` encodes the change for the
    /// shared journal unless it is already in burst mode.
    #[inline]
    pub(crate) fn item(&self, build: impl FnOnce() -> Option<Update>, full_size: usize) {
        let Some(target) = &self.0 else { return };
        if target.hub.count.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(slot) = target.hub.slot(target.index) {
            let (fb, pending) = slot.mark_item(build, full_size);
            target.hub.record_stats(fb, pending);
            target.hub.notify();
        }
    }

    /// Every key of a keyed state changed (reset).
    #[inline]
    pub(crate) fn full_all_keys(&self) {
        self.full();
    }

    /// `key` of a keyed state changed in a way only a snapshot describes, or
    /// was removed.
    #[inline]
    pub(crate) fn full_key(&self, key: u32, size: KeyedSize) {
        let Some(target) = &self.0 else { return };
        if target.hub.count.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(slot) = target.hub.slot(target.index) {
            let (fb, pending) = slot.mark_key(key, KeyChange::Full, size);
            target.hub.record_stats(fb, pending);
            target.hub.notify();
        }
    }

    /// `key` of a keyed state was set as a whole.
    #[inline]
    pub(crate) fn base_key(&self, key: u32, base: Option<&Update>, size: KeyedSize) {
        let Some(target) = &self.0 else { return };
        if target.hub.count.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(slot) = target.hub.slot(target.index) {
            let (fb, pending) = slot.mark_key(key, KeyChange::Base(base), size);
            target.hub.record_stats(fb, pending);
            target.hub.notify();
        }
    }

    /// A partial change of `key` of a keyed state.
    #[inline]
    pub(crate) fn update_key(&self, key: u32, update: Option<&Update>, size: KeyedSize) {
        let Some(target) = &self.0 else { return };
        if target.hub.count.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(slot) = target.hub.slot(target.index) {
            let (fb, pending) = slot.mark_key(key, KeyChange::Update(update), size);
            target.hub.record_stats(fb, pending);
            target.hub.notify();
        }
    }

    /// A take of `key` (0 for a state without keys); `cached` when cached.
    #[inline]
    pub(crate) fn take(&self, key: u32, take: Option<&Update>, cached: bool) {
        let Some(target) = &self.0 else { return };
        if target.hub.count.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(slot) = target.hub.slot(target.index) {
            let (fb, pending) = slot.mark_take(key, take, cached);
            target.hub.record_stats(fb, pending);
            target.hub.notify();
        }
    }

    /// A removal or reset of a take state.
    #[inline]
    pub(crate) fn take_control(&self, control: TakeControl, message: Option<&Update>) {
        let Some(target) = &self.0 else { return };
        if target.hub.count.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(slot) = target.hub.slot(target.index) {
            let (fb, pending) = slot.mark_take_control(control, message);
            target.hub.record_stats(fb, pending);
            target.hub.notify();
        }
    }
}

#[cfg(test)]
mod tests;
