use std::any::Any;
use std::collections::{VecDeque, hash_map::Entry};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use bytes::Bytes;
use parking_lot::Mutex;

use crate::LOG_TARGET;
use crate::event::{Event, WaitOutcome};
use crate::hashing::{MAX_RESERVED_ID, NoHashMap, NoHashSet};
use crate::protocol::{FastVec, Role, serialize_to_data};
use crate::server_core::admission::ClientInfo;

pub(crate) const LOGGING_ID: u64 = 0;
/// A client connected; the change carries its `ClientInfo` as attachment.
pub(crate) const ON_CONNECT_ID: u64 = 1;
/// A client disconnected; the change carries its `ClientInfo` as attachment.
pub(crate) const ON_DISCONNECT_ID: u64 = 2;
/// A client reported a message, the change's value; the change carries the
/// client's `ClientInfo` as attachment.
pub(crate) const CLIENT_MESSAGE_ID: u64 = 3;
/// A client asks to connect; the change carries the request as attachment.
pub(crate) const ON_CONNECT_REQUEST_ID: u64 = 4;

/// The id whose callbacks `id` is delivered in turn with: connects and
/// disconnects form one stream, so the disconnect of a client never runs
/// before or alongside its connect, whichever worker takes it. Every other
/// id is a stream of its own.
#[inline]
fn lane(id: u64) -> u64 {
    match id {
        ON_DISCONNECT_ID => ON_CONNECT_ID,
        id => id,
    }
}

/// Characters of a client's message logged without a callback, the ellipsis
/// that marks the cut included.
const MAX_CLIENT_MESSAGE: usize = 300;

/// What a change carries for its callbacks besides its bytes.
pub(crate) type Attachment = Arc<dyn Any + Send + Sync>;

/// What one sender has waiting in the queue: the changes it stored that no
/// consumer has claimed yet, and their bytes.
#[derive(Default)]
pub(crate) struct Outstanding {
    count: AtomicUsize,
    bytes: AtomicUsize,
}

impl Outstanding {
    /// Reserves room for one more change of `bytes`, unless that would put
    /// more than `max_count` changes or `max_bytes` bytes in waiting. The
    /// room is freed when the returned hold is dropped, which the queue does
    /// when the change is claimed or dropped.
    pub(crate) fn reserve(
        self: &Arc<Self>,
        bytes: usize,
        max_count: usize,
        max_bytes: usize,
    ) -> Option<Hold> {
        if self.count.fetch_add(1, Ordering::AcqRel) >= max_count {
            self.count.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        let before = self.bytes.fetch_add(bytes, Ordering::AcqRel);
        if before.saturating_add(bytes) > max_bytes {
            self.bytes.fetch_sub(bytes, Ordering::AcqRel);
            self.count.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Hold {
            of: self.clone(),
            bytes,
            also: None,
        })
    }

    /// The changes waiting.
    #[cfg(test)]
    pub(crate) fn count(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    /// The bytes of the changes waiting.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Acquire)
    }
}

/// Room reserved in an [`Outstanding`], freed when it is dropped.
pub(crate) struct Hold {
    of: Arc<Outstanding>,
    bytes: usize,
    /// Room reserved in another one, freed with this.
    also: Option<Box<Hold>>,
}

impl Hold {
    /// One hold that frees the room of both.
    pub(crate) fn and(mut self, other: Hold) -> Hold {
        debug_assert!(self.also.is_none());
        self.also = Some(Box::new(other));
        self
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.of.bytes.fetch_sub(self.bytes, Ordering::AcqRel);
        self.of.count.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A stored change. `previous` is only ever set by a `Value`, which is the sole
/// state that keeps a value to be replaced; a `Signal` stores nothing, so it has
/// no previous value to report.
struct Change {
    value: Bytes,
    previous: Option<Bytes>,
    attachment: Option<Attachment>,
    /// Dropped with the change when it is claimed or dropped unclaimed.
    _hold: Option<Hold>,
}

enum Signal {
    Single(Change),
    Queue(VecDeque<Change>),
}

struct ChangedInner {
    values: NoHashMap<u64, Signal>, // stored signals
    /// Scheduling order: one entry per pending delivery, so a single-mode id appears
    /// once however often it changes, and a queued id once per queued change.
    ///
    /// Invariant: an id has at least as many entries as pending deliveries (a
    /// `Single` counts as one). `set` relies on it to skip pushing for a coalesced
    /// change. Entries beyond that are stale (left behind by `set_to_single` or by a
    /// drained queue); `get` drops them when it reaches them.
    indexes: Vec<u64>,
    /// The lanes (see [`lane`]) a worker is delivering: an id is not handed
    /// out while its lane is in here.
    blocked_list: NoHashSet<u64>,
    /// The attachment of the change each blocked id is delivering. It goes
    /// when the id is released, so it lives exactly as long as the callbacks
    /// of its change run, whether or not one of them looks at it.
    delivering: NoHashMap<u64, Attachment>,
    registered: NoHashMap<u64, bool>, // ids registered to be signaled -> wants previous value
    /// Ids whose pending changes survive a disconnect, like the reserved ones.
    persistent: NoHashSet<u64>,
}

impl ChangedInner {
    fn new() -> Self {
        Self {
            values: NoHashMap::default(),
            indexes: Vec::new(),
            blocked_list: NoHashSet::default(),
            delivering: NoHashMap::default(),
            registered: NoHashMap::default(),
            persistent: NoHashSet::default(),
        }
    }

    fn clear(&mut self) {
        let persistent = &self.persistent;
        self.values.retain(|id, signal| match signal {
            _ if *id <= MAX_RESERVED_ID || persistent.contains(id) => true,
            // An empty queue is what records queue mode, so keep it and drop
            // only the pending changes.
            Signal::Queue(queue) => {
                queue.clear();
                true
            }
            Signal::Single(_) => false,
        });
        self.indexes
            .retain(|id| *id <= MAX_RESERVED_ID || persistent.contains(id));
        // Keep claimed ids blocked: their callbacks may still be running and are
        // released when the worker passes the id back.
    }

    /// Stores a change of `id`. Gives `value` back if `id` is not
    /// registered, so the change is dropped.
    fn set(
        &mut self,
        id: u64,
        value: Bytes,
        previous: Option<Bytes>,
        attachment: Option<Attachment>,
        event: &Event,
    ) -> Option<Bytes> {
        self.set_held(id, value, previous, attachment, None, event)
            .map(|(value, _)| value)
    }

    /// Like [`Self::set`]; the change keeps `hold` until it is claimed or
    /// dropped. Gives `value` and `hold` back if `id` is not registered.
    fn set_held(
        &mut self,
        id: u64,
        value: Bytes,
        previous: Option<Bytes>,
        attachment: Option<Attachment>,
        hold: Option<Hold>,
        event: &Event,
    ) -> Option<(Bytes, Option<Hold>)> {
        if !self.registered.contains_key(&id) {
            return Some((value, hold));
        }

        match self.values.entry(id) {
            Entry::Vacant(e) => {
                e.insert(Signal::Single(Change {
                    value,
                    previous,
                    attachment,
                    _hold: hold,
                }));
                self.indexes.push(id);
            }
            Entry::Occupied(mut e) => match e.get_mut() {
                Signal::Single(v) => {
                    // A pending single change is overwritten rather than queued, so keep
                    // the oldest unconsumed previous value. That way `previous` is always
                    // the value the consumer was last told about: for a -> b -> c where
                    // only c is delivered, it sees (c, a) and can still diff against its
                    // own view. Reporting b would name a value it never received.
                    let previous = v.previous.take().or(previous);
                    *v = Change {
                        value,
                        previous,
                        attachment,
                        _hold: hold,
                    };
                    // Already scheduled (see `indexes`), and it keeps its place, so
                    // nothing is pushed. While a callback holds the id, a stream of
                    // changes would otherwise pile up entries every `get` walks past.
                }
                Signal::Queue(v) => {
                    v.push_back(Change {
                        value,
                        previous,
                        attachment,
                        _hold: hold,
                    });
                    self.indexes.push(id);
                }
            },
        }

        if !self.blocked_list.contains(&lane(id)) {
            event.set_one();
        }
        None
    }

    /// Drops the pending changes of `id` and keeps its mode: an empty queue
    /// is what records queue mode, so a queue is emptied, not removed.
    fn drop_pending(&mut self, id: u64) {
        if let Entry::Occupied(mut e) = self.values.entry(id) {
            match e.get_mut() {
                Signal::Queue(queue) => queue.clear(),
                Signal::Single(_) => {
                    e.remove();
                }
            }
        }
    }

    /// Ends the delivery `id` was blocked for.
    fn release(&mut self, id: u64) {
        self.blocked_list.remove(&lane(id));
        self.delivering.remove(&id);
    }

    fn get_id(&mut self, id: u64) -> Option<Change> {
        match self.values.remove(&id) {
            None => None,
            Some(Signal::Single(v)) => {
                self.indexes.retain(|&single_id| single_id != id);
                Some(v)
            }
            Some(Signal::Queue(mut queue)) => {
                let val = queue.pop_front();
                self.values.insert(id, Signal::Queue(queue));
                val
            }
        }
    }

    fn get(&mut self, last_id: Option<u64>) -> Option<(u64, Bytes, Option<Bytes>)> {
        if let Some(last_id) = last_id {
            self.release(last_id);
        }

        let mut pos = 0;
        while pos < self.indexes.len() {
            let id = self.indexes[pos];

            if self.blocked_list.contains(&lane(id)) {
                pos += 1;
                continue;
            }

            self.indexes.remove(pos);

            let Some(&wants_previous) = self.registered.get(&id) else {
                self.drop_pending(id);
                continue;
            };

            if let Some(change) = self.get_id(id) {
                self.blocked_list.insert(lane(id));
                if let Some(attachment) = change.attachment {
                    self.delivering.insert(id, attachment);
                }
                let previous = match wants_previous {
                    true => change.previous,
                    false => None,
                };
                return Some((id, change.value, previous));
            }
        }

        None
    }

    fn set_to_queue(&mut self, id: u64) {
        if let Some(signal) = self.values.remove(&id) {
            let res = match signal {
                Signal::Single(v) => {
                    let mut vec = VecDeque::new();
                    vec.push_back(v);
                    vec
                }
                Signal::Queue(vec) => vec,
            };
            self.values.insert(id, Signal::Queue(res));
        } else {
            self.values.insert(id, Signal::Queue(VecDeque::new()));
        }
    }

    fn set_to_single(&mut self, id: u64) {
        // Server events and transfer endpoints report every event, in order.
        if id <= MAX_RESERVED_ID || self.persistent.contains(&id) {
            return;
        }
        if let Some(signal) = self.values.remove(&id) {
            let res = match signal {
                Signal::Single(v) => Some(v),
                // Only the newest queued change survives, so it inherits the oldest
                // unconsumed previous -- same reasoning as the coalescing branch in
                // `set`. Popping first is what makes that correct: afterwards the
                // front is necessarily an older change, or the queue held at most one
                // and there is nothing older to inherit.
                Signal::Queue(mut vec) => vec.pop_back().map(|mut newest| {
                    if let Some(oldest) = vec.front_mut().and_then(|c| c.previous.take()) {
                        newest.previous = Some(oldest);
                    }
                    newest
                }),
            };

            if let Some(res) = res {
                self.values.insert(id, Signal::Single(res));
            }
        }
    }
}

/// Result of [`SignalsManager::claim`].
pub(crate) enum Claim {
    /// A claimed change: id, value, and the previous value when registered for it.
    Ready(u64, Bytes, Option<Bytes>),
    /// The deadline passed without a change.
    TimedOut,
    /// [`SignalsManager::close`] was called.
    Closed,
}

#[derive(Clone)]
pub(crate) struct SignalsManager {
    event: Event,
    values: Arc<Mutex<ChangedInner>>,
    closed: Arc<AtomicBool>,
    /// Whether a consumer is registered for [`LOGGING_ID`], kept beside the
    /// registrations so that logging can ask without their lock.
    log_consumer: Arc<AtomicBool>,
}

impl SignalsManager {
    pub(crate) fn new() -> Self {
        let mut values = ChangedInner::new();
        // Server events are never coalesced, whichever front-end runs the server.
        for id in [
            LOGGING_ID,
            ON_CONNECT_ID,
            ON_DISCONNECT_ID,
            CLIENT_MESSAGE_ID,
            ON_CONNECT_REQUEST_ID,
        ] {
            values.set_to_queue(id);
        }
        Self {
            event: Event::new(),
            values: Arc::new(Mutex::new(values)),
            closed: Arc::new(AtomicBool::new(false)),
            log_consumer: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn set(&self, id: u64, value: Bytes) {
        self.values.lock().set(id, value, None, None, &self.event);
    }

    /// Like [`Self::set`], but the change carries `attachment`: the callbacks
    /// that run for it read it with [`Self::attachment`]. It is dropped when
    /// they have run, or with the change if it is never delivered.
    ///
    /// Returns whether the change was stored, which it is not when no
    /// consumer is registered for `id`.
    pub(crate) fn set_attached(&self, id: u64, value: Bytes, attachment: Attachment) -> bool {
        self.values
            .lock()
            .set(id, value, None, Some(attachment), &self.event)
            .is_none()
    }

    /// The attachment of the change the callbacks of `id` are running for.
    /// Only a callback of `id` may ask: outside of one the answer is `None`,
    /// or belongs to a delivery the caller is not part of.
    pub(crate) fn attachment(&self, id: u64) -> Option<Attachment> {
        self.values.lock().delivering.get(&id).cloned()
    }

    /// Like [`Self::set`], but records the value being replaced. Only a `Value` has
    /// one; the previous value is delivered to consumers that registered for it (see
    /// [`Self::set_register`]) and dropped for those that did not.
    pub(crate) fn set_with_previous(&self, id: u64, value: Bytes, previous: Bytes) {
        self.values
            .lock()
            .set(id, value, Some(previous), None, &self.event);
    }

    pub(crate) fn reset(&self) {
        self.values.lock().clear();
    }

    /// Logs one of the server's diagnostics with the `log` crate, target
    /// `egui_states`, and passes it to a registered consumer: the Python
    /// server forwards it to Python's `logging`.
    ///
    /// The message is formatted only for someone who takes it: without a
    /// consumer and an enabled logger, a call costs two atomic loads.
    fn log(&self, level: log::Level, message: &dyn fmt::Display) {
        self.log_held(level, message, None);
    }

    /// Like [`Self::log`]; the record passed to the consumer keeps `hold`
    /// until it is claimed.
    fn log_held(&self, level: log::Level, message: &dyn fmt::Display, hold: Option<Hold>) {
        if !self.log_consumer.load(Ordering::Relaxed) {
            log::log!(target: LOG_TARGET, level, "{message}");
            return;
        }
        let text = message.to_string();
        log::log!(target: LOG_TARGET, level, "{text}");
        // The level ids the Python server maps to its own levels.
        let id: u8 = match level {
            log::Level::Trace | log::Level::Debug => 0,
            log::Level::Info => 1,
            log::Level::Warn => 2,
            log::Level::Error => 3,
        };
        let mut data = FastVec::<64>::new();
        if serialize_to_data(&id, &mut data).is_ok() && serialize_to_data(&text, &mut data).is_ok()
        {
            self.values.lock().set_held(
                LOGGING_ID,
                data.into_bytes(),
                None,
                None,
                hold,
                &self.event,
            );
        }
    }

    /// A routine detail of a connection, for tracing a problem.
    #[inline]
    pub(crate) fn debug(&self, message: impl fmt::Display) {
        self.log(log::Level::Debug, &message);
    }

    /// A connection's life cycle: a client came, left or was turned away by
    /// the application.
    #[inline]
    pub(crate) fn info(&self, message: impl fmt::Display) {
        self.log(log::Level::Info, &message);
    }

    /// A client misbehaved, was refused or was lost; the server goes on.
    #[inline]
    pub(crate) fn warning(&self, message: impl fmt::Display) {
        self.log(log::Level::Warn, &message);
    }

    /// The server or the application failed at something it should manage.
    #[inline]
    pub(crate) fn error(&self, message: impl fmt::Display) {
        self.log(log::Level::Error, &message);
    }

    /// Tells the callbacks that `client` connected.
    #[inline]
    pub(crate) fn on_connect(&self, client: &ClientInfo) {
        self.set_attached(ON_CONNECT_ID, Bytes::new(), Arc::new(client.clone()));
    }

    /// Tells the callbacks that `client` disconnected.
    #[inline]
    pub(crate) fn on_disconnect(&self, client: &ClientInfo) {
        self.set_attached(ON_DISCONNECT_ID, Bytes::new(), Arc::new(client.clone()));
    }

    /// Passes a diagnostic message of `client` to the application's
    /// callback. Without one it is logged as a warning: the message is how a
    /// client reports its errors, and they must not get lost.
    pub(crate) fn client_message(&self, client: &ClientInfo, message: Bytes) {
        self.client_message_held(client, message, None);
    }

    /// Like [`Self::client_message`]; the message keeps `hold` until a
    /// callback or the log consumer claims it.
    pub(crate) fn client_message_held(
        &self,
        client: &ClientInfo,
        message: Bytes,
        hold: Option<Hold>,
    ) {
        let attachment: Attachment = Arc::new(client.clone());
        // Checked and stored under one lock: a callback unregistered in
        // between would drop the message without a warning.
        let Some((message, hold)) = self.values.lock().set_held(
            CLIENT_MESSAGE_ID,
            message,
            None,
            Some(attachment),
            hold,
            &self.event,
        ) else {
            return;
        };
        let role = match client.role() {
            Role::Active => "active",
            Role::Passive => "passive",
        };
        // Read only when it is logged, and shown cut: the text comes from the
        // client, which may send a whole WebSocket frame of it.
        let text = fmt::from_fn(|f| {
            write!(f, "the client {} ({role}) ", client.address())?;
            match postcard::take_from_bytes::<&str>(&message) {
                Ok((text, _)) => {
                    f.write_str("reported: ")?;
                    // A longer text shows the ellipsis in place of its last
                    // character that fits.
                    let mut chars = text.char_indices();
                    match chars.nth(MAX_CLIENT_MESSAGE - 1).zip(chars.next()) {
                        Some(((cut, _), _)) => write!(f, "{}…", &text[..cut]),
                        None => f.write_str(text),
                    }
                }
                Err(_) => f.write_str("sent a message that cannot be read"),
            }
        });
        self.log_held(log::Level::Warn, &text, hold);
    }

    /// Claims the next registered change, waiting until `deadline` (`None`
    /// waits indefinitely).
    ///
    /// `release` passes back the id the caller claimed last, in the same lock
    /// as the claim. The returned id stays blocked for every other consumer
    /// until the caller passes it back here or to [`Self::release`], which it
    /// must do exactly once, so the callbacks of one state never run
    /// concurrently. A connect and a disconnect block each other the same
    /// way, so the server's client events run one at a time, in the order
    /// they were queued.
    pub(crate) fn claim(&self, mut release: Option<u64>, deadline: Option<Instant>) -> Claim {
        loop {
            if self.closed.load(Ordering::Acquire) {
                // Nothing is claimed any more, but the delivery the caller
                // comes back from has ended, and so has its attachment.
                if let Some(id) = release.take() {
                    self.values.lock().release(id);
                }
                return Claim::Closed;
            }
            if let Some((id, value, previous)) = self.values.lock().get(release.take()) {
                // The event is a flag and `notify(1)` does not add listeners,
                // so two changes that arrive before any waiter wakes up are
                // announced only once. Pass the wake-up on, so another waiter
                // checks for a second ready id instead of sleeping until the
                // next change.
                self.event.set_one();
                return Claim::Ready(id, value, previous);
            }
            match self.event.wait_clear_deadline(&self.closed, deadline) {
                WaitOutcome::Set => {}
                WaitOutcome::Stopped => return Claim::Closed,
                WaitOutcome::TimedOut => return Claim::TimedOut,
            }
        }
    }

    /// Claims a change that is already pending, like [`Self::claim`] without
    /// waiting.
    #[cfg(test)]
    pub(crate) fn try_claim(&self, release: Option<u64>) -> Option<(u64, Bytes, Option<Bytes>)> {
        let change = self.values.lock().get(release);
        if change.is_some() {
            self.event.set_one();
        }
        change
    }

    /// Releases a claimed id that will never be passed back to
    /// [`Self::claim`], because the caller failed before it could use the
    /// value.
    #[cfg(any(feature = "python", test))]
    pub(crate) fn release(&self, id: u64) {
        self.values.lock().release(id);
        // Anything that arrived while the id was blocked did not set the event
        // (`ChangedInner::set` skips blocked ids), so wake a waiter to drain it.
        // A spurious wake-up is harmless: the waiter just finds nothing.
        self.event.set_one();
    }

    /// Permanently wakes every waiter in [`Self::claim`] and makes it return
    /// [`Claim::Closed`], so the workers waiting on it can exit.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.event.set();
    }

    /// Registers `id` to be signaled. `with_previous` asks for the replaced value to
    /// be delivered alongside the new one; consumers that do not ask never see it, so
    /// they never pay to decode it. Callers with several consumers per id must pass
    /// the aggregate -- `true` if any of them wants the previous value.
    pub(crate) fn set_register(&self, id: u64, register: bool, with_previous: bool) {
        let mut w = self.values.lock();
        if register {
            w.registered.insert(id, with_previous);
        } else {
            w.registered.remove(&id);
            w.drop_pending(id);
            w.indexes.retain(|queued_id| *queued_id != id);
        }
        if id == LOGGING_ID {
            // Stored under the lock, so it follows the registration.
            self.log_consumer.store(register, Ordering::Relaxed);
        }
    }

    pub(crate) fn set_to_queue(&self, id: u64) {
        self.values.lock().set_to_queue(id);
    }

    /// Whether a consumer is registered for `id`; changes of other ids are
    /// dropped.
    pub(crate) fn is_registered(&self, id: u64) -> bool {
        self.values.lock().registered.contains_key(&id)
    }

    /// Keeps every event of `id` in order and through a disconnect: the
    /// events of a transfer endpoint report transfers that the disconnect
    /// itself ends.
    pub(crate) fn set_persistent(&self, id: u64) {
        let mut values = self.values.lock();
        values.set_to_queue(id);
        values.persistent.insert(id);
    }

    pub(crate) fn set_to_single(&self, id: u64) {
        self.values.lock().set_to_single(id);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::protocol::{deserialize_value, serialize};

    /// The client of the message tests.
    fn client() -> ClientInfo {
        ClientInfo::new(7, "127.0.0.1:5000".into(), Role::Active, String::new())
    }

    /// Room in an `Outstanding` is bounded by count and by bytes, and a
    /// held change frees its room when it is claimed, also when it was
    /// logged for want of a callback, or when it is dropped unclaimed.
    #[test]
    fn a_held_change_frees_its_room_when_it_leaves_the_queue() {
        let outstanding = Arc::new(Outstanding::default());
        let first = outstanding.reserve(60, 2, 100).unwrap();
        assert!(outstanding.reserve(41, 2, 100).is_none(), "over the bytes");
        let second = outstanding.reserve(40, 2, 100).unwrap();
        assert!(outstanding.reserve(0, 2, 100).is_none(), "over the count");
        drop(first);
        assert_eq!(outstanding.count(), 1);
        drop(second);
        assert_eq!(outstanding.count(), 0);

        let manager = SignalsManager::new();
        manager.set_register(CLIENT_MESSAGE_ID, true, false);
        manager.set_register(LOGGING_ID, true, false);
        let client = ClientInfo::new(1, "127.0.0.1:1".into(), Role::Passive, String::new());
        for _ in 0..2 {
            let hold = outstanding.reserve(4, 4, 100);
            manager.client_message_held(&client, Bytes::from_static(b"oops"), hold);
        }
        assert_eq!(outstanding.count(), 2);
        let (id, _, _) = manager.try_claim(None).unwrap();
        assert_eq!(id, CLIENT_MESSAGE_ID);
        assert_eq!(outstanding.count(), 1);
        manager.set_register(CLIENT_MESSAGE_ID, false, false);
        assert_eq!(outstanding.count(), 0, "dropped unclaimed");

        let hold = outstanding.reserve(4, 4, 100);
        manager.client_message_held(&client, Bytes::from_static(b"oops"), hold);
        assert_eq!(outstanding.count(), 1, "logged");
        let (id, _, _) = manager.try_claim(Some(id)).unwrap();
        assert_eq!(id, LOGGING_ID);
        assert_eq!(outstanding.count(), 0);
    }

    /// A caller that fails before passing an id back to `claim` must not
    /// strand it: `release` is what keeps signals queued behind it reachable.
    #[test]
    fn release_frees_an_id_that_was_never_passed_back() {
        if crate::test_support::isolated() {
            return;
        }
        let manager = SignalsManager::new();
        manager.set_register(5, true, false);
        manager.set_register(9, true, false);

        manager.set(5, Bytes::from_static(b"first"));
        assert_eq!(claim_ready(&manager, None).0, 5);

        // A second signal for 5 queues silently -- it is blocked, so no wake-up
        // is sent and only 9 is reachable.
        manager.set(5, Bytes::from_static(b"stranded"));
        manager.set(9, Bytes::from_static(b"other"));
        assert_eq!(
            claim_ready(&manager, None).0,
            9,
            "5 must stay blocked while its holder has not released it"
        );

        // Nothing else will ever release 5, since the caller that took it
        // failed before it could pass it back.
        manager.release(5);

        // Bounded, so a regression fails instead of blocking forever.
        let (sender, receiver) = mpsc::channel();
        let waiter = manager.clone();
        thread::spawn(move || {
            let _ = sender.send(claim_ready(&waiter, None).0);
        });
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(2)).ok(),
            Some(5),
            "the signal queued behind 5 should be reachable again"
        );
    }

    /// Workers waiting without a deadline have no other exit; `close` must
    /// release every one of them, and later claims must not block.
    #[test]
    fn close_wakes_every_blocked_claim() {
        if crate::test_support::isolated() {
            return;
        }
        let manager = SignalsManager::new();
        manager.set_register(5, true, false);

        let (sender, receiver) = mpsc::channel();
        for _ in 0..2 {
            let waiter = manager.clone();
            let sender = sender.clone();
            thread::spawn(move || {
                let closed = matches!(waiter.claim(None, None), Claim::Closed);
                let _ = sender.send(closed);
            });
        }
        assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err());

        manager.close();
        for _ in 0..2 {
            assert_eq!(
                receiver.recv_timeout(Duration::from_secs(2)).ok(),
                Some(true)
            );
        }
        manager.set(5, b("pending"));
        assert!(matches!(manager.claim(None, None), Claim::Closed));
    }

    /// In single mode changes coalesce, and the consumer only ever learns about the
    /// survivor. Reporting the immediate predecessor would name a value it never
    /// received, so the oldest unconsumed previous has to be carried forward.
    #[test]
    fn coalesced_changes_keep_the_previous_value_the_consumer_last_saw() {
        let manager = SignalsManager::new();
        manager.set_register(10, true, true);

        // a -> b -> c, all before anything is consumed.
        manager.set_with_previous(10, b("b"), b("a"));
        manager.set_with_previous(10, b("c"), b("b"));

        let (id, value, previous) = next(&manager, None);
        assert_eq!(id, 10);
        assert_eq!(value, b("c"));
        assert_eq!(
            previous,
            Some(b("a")),
            "previous must be the last value delivered, not the skipped intermediate"
        );
    }

    #[test]
    fn queued_changes_each_keep_their_own_previous_value() {
        let manager = SignalsManager::new();
        manager.set_register(11, true, true);
        manager.set_to_queue(11);

        manager.set_with_previous(11, b("b"), b("a"));
        manager.set_with_previous(11, b("c"), b("b"));

        // Every queued change is delivered, so the chain is already contiguous.
        let (_, value, previous) = next(&manager, None);
        assert_eq!((value, previous), (b("b"), Some(b("a"))));
        let (_, value, previous) = next(&manager, Some(11));
        assert_eq!((value, previous), (b("c"), Some(b("b"))));
    }

    /// Collapsing a queue drops every change but the newest, so the survivor has to
    /// inherit the oldest previous -- same reasoning as coalescing in single mode.
    #[test]
    fn collapsing_a_queue_keeps_the_oldest_previous_value() {
        let manager = SignalsManager::new();
        manager.set_register(12, true, true);
        manager.set_to_queue(12);

        manager.set_with_previous(12, b("b"), b("a"));
        manager.set_with_previous(12, b("c"), b("b"));
        manager.set_to_single(12);

        let (_, value, previous) = next(&manager, None);
        assert_eq!((value, previous), (b("c"), Some(b("a"))));
    }

    /// With a single queued change there is nothing older to inherit, so it has to
    /// keep its own previous -- the front and the back are the same element here.
    #[test]
    fn collapsing_a_queue_of_one_keeps_that_change_untouched() {
        let manager = SignalsManager::new();
        manager.set_register(15, true, true);
        manager.set_to_queue(15);

        manager.set_with_previous(15, b("b"), b("a"));
        manager.set_to_single(15);

        let (_, value, previous) = next(&manager, None);
        assert_eq!((value, previous), (b("b"), Some(b("a"))));
    }

    /// An empty queue is reachable (`set_to_queue` on an id with nothing pending), and
    /// collapsing it must leave the id behaving as a plain single from then on.
    #[test]
    fn collapsing_an_empty_queue_leaves_the_id_in_single_mode() {
        let manager = SignalsManager::new();
        manager.set_register(16, true, true);
        manager.set_to_queue(16);
        manager.set_to_single(16);

        manager.set_with_previous(16, b("b"), b("a"));
        manager.set_with_previous(16, b("c"), b("b"));

        // Coalesced rather than queued, which is what single mode means.
        let (_, value, previous) = next(&manager, None);
        assert_eq!((value, previous), (b("c"), Some(b("a"))));
        assert!(manager.values.lock().get(Some(16)).is_none());
    }

    /// The previous value is always stored, so registering for it later is not racy,
    /// but a consumer that did not ask must never be handed it -- that is what keeps
    /// the eager Python decode off the fast path.
    #[test]
    fn previous_value_is_withheld_from_consumers_that_did_not_register_for_it() {
        let manager = SignalsManager::new();
        manager.set_register(13, true, false);

        manager.set_with_previous(13, b("new"), b("old"));
        let (_, value, previous) = next(&manager, None);
        assert_eq!(value, b("new"));
        assert_eq!(previous, None);

        // Registering for it afterwards reaches the value stored in the meantime:
        // it was kept all along, only masked on the way out.
        manager.set_register(13, true, true);
        manager.set_with_previous(13, b("newer"), b("new"));
        let (_, value, previous) = next(&manager, Some(13));
        assert_eq!((value, previous), (b("newer"), Some(b("new"))));
    }

    /// A `Signal` stores no value, so it has nothing to report as previous.
    #[test]
    fn a_signal_reports_no_previous_value_even_when_registered_for_one() {
        let manager = SignalsManager::new();
        manager.set_register(14, true, true);

        manager.set(14, b("fired"));
        let (_, value, previous) = next(&manager, None);
        assert_eq!(value, b("fired"));
        assert_eq!(previous, None);
    }

    /// A claimed id stays with its worker until passed back as `last_id`, which is
    /// what keeps the callbacks of one state from running concurrently.
    #[test]
    fn a_claimed_id_is_not_handed_out_again_until_it_is_passed_back() {
        let manager = SignalsManager::new();
        manager.set_register(20, true, false);

        manager.set(20, b("first"));
        assert_eq!(next(&manager, None).0, 20);
        manager.set(20, b("second"));
        assert!(
            manager.values.lock().get(None).is_none(),
            "another worker claimed an id that is still running"
        );
        let (id, value, _) = next(&manager, Some(20));
        assert_eq!((id, value), (20, b("second")));
    }

    /// A disconnect resets the pending changes, but a worker may still be running
    /// the callback it claimed before. Unblocking that id lets a second worker run
    /// the same state's callbacks concurrently.
    #[test]
    fn reset_keeps_a_claimed_id_blocked() {
        let manager = SignalsManager::new();
        manager.set_register(21, true, false);

        manager.set(21, b("before disconnect"));
        assert_eq!(next(&manager, None).0, 21);
        manager.reset();
        manager.set(21, b("after reconnect"));
        assert!(
            manager.values.lock().get(None).is_none(),
            "reset released an id whose callback is still running"
        );
        let (id, value, _) = next(&manager, Some(21));
        assert_eq!((id, value), (21, b("after reconnect")));
    }

    /// Connects and disconnects are one stream: while a worker runs the
    /// callbacks of one, no other worker may take the next, or a client's
    /// `on_disconnect` could run before or alongside its `on_connect`.
    #[test]
    fn connects_and_disconnects_are_delivered_one_at_a_time_in_order() {
        let manager = SignalsManager::new();
        manager.set_register(ON_CONNECT_ID, true, false);
        manager.set_register(ON_DISCONNECT_ID, true, false);
        let one = client();
        let two = ClientInfo::new(8, "127.0.0.1:5001".into(), Role::Passive, String::new());
        manager.on_connect(&one);
        manager.on_connect(&two);
        manager.on_disconnect(&two);
        manager.on_disconnect(&one);

        let mut order = Vec::new();
        let mut last = None;
        for _ in 0..4 {
            let (id, _, _) = manager.try_claim(last).unwrap();
            // A second worker finds nothing while this one delivers.
            assert!(
                manager.try_claim(None).is_none(),
                "another worker took a client event while {id} is delivered"
            );
            let attachment = manager.attachment(id).unwrap();
            let serial = attachment.downcast::<ClientInfo>().unwrap().serial();
            order.push((id, serial));
            last = Some(id);
        }
        assert_eq!(
            order,
            [
                (ON_CONNECT_ID, 7),
                (ON_CONNECT_ID, 8),
                (ON_DISCONNECT_ID, 8),
                (ON_DISCONNECT_ID, 7)
            ]
        );
    }

    /// Pins current behavior: a disconnect discards the client's pending changes
    /// that no callback has claimed yet, but keeps the server's own events.
    #[test]
    fn reset_discards_pending_client_changes_and_keeps_system_events() {
        let manager = SignalsManager::new();
        manager.set_register(22, true, false);
        manager.set_register(LOGGING_ID, true, false);
        manager.set_register(ON_DISCONNECT_ID, true, false);

        manager.set(22, b("pending"));
        manager.error("logged");
        manager.on_disconnect(&client());
        manager.reset();

        let mut claimed = Vec::new();
        let mut last = None;
        while let Some((id, _, _)) = manager.values.lock().get(last) {
            claimed.push(id);
            last = Some(id);
        }
        assert_eq!(claimed, [LOGGING_ID, ON_DISCONNECT_ID]);
    }

    /// Logging must cost nothing when nobody listens: a message is formatted
    /// only for a consumer, or for a logger the application installed.
    #[test]
    fn a_message_nobody_takes_is_not_formatted() {
        // No other test may install a logger in this process.
        if crate::test_support::isolated() {
            return;
        }
        struct Message<'a>(&'a AtomicBool);
        impl fmt::Display for Message<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.store(true, Ordering::Relaxed);
                f.write_str("message")
            }
        }
        let manager = SignalsManager::new();
        let formatted = AtomicBool::new(false);

        manager.error(Message(&formatted));
        assert!(!formatted.load(Ordering::Relaxed));
        assert!(manager.try_claim(None).is_none());

        manager.set_register(LOGGING_ID, true, false);
        manager.error(Message(&formatted));
        assert!(formatted.swap(false, Ordering::Relaxed));
        let (id, value, _) = next(&manager, None);
        // The level id of an error, then the text with its length.
        assert_eq!((id, &value[..]), (LOGGING_ID, &b"\x03\x07message"[..]));

        manager.set_register(LOGGING_ID, false, false);
        manager.error(Message(&formatted));
        assert!(!formatted.load(Ordering::Relaxed));
    }

    /// A client reports its errors with a message. The application's callback
    /// takes it; without one it is logged, so it is never dropped unseen.
    #[test]
    fn a_client_message_without_a_callback_is_logged() {
        let manager = SignalsManager::new();
        manager.set_register(LOGGING_ID, true, false);
        let report = serialize::<String, 32>(&"too large".to_string())
            .unwrap()
            .into_bytes();

        manager.client_message(&client(), report.clone());
        let (id, logged, _) = next(&manager, None);
        assert_eq!(id, LOGGING_ID);
        let (level, used) = deserialize_value::<u8>(&logged).unwrap();
        let (text, _) = deserialize_value::<String>(&logged[used..]).unwrap();
        // 2 is the level id of a warning.
        assert_eq!(
            (level, text.as_str()),
            (2, "the client 127.0.0.1:5000 (active) reported: too large")
        );

        // The callback receives the text and, as attachment, the sender.
        manager.set_register(CLIENT_MESSAGE_ID, true, false);
        manager.client_message(&client(), report.clone());
        let (id, delivered, _) = next(&manager, Some(LOGGING_ID));
        assert_eq!((id, delivered), (CLIENT_MESSAGE_ID, report.clone()));
        let sender = manager
            .attachment(CLIENT_MESSAGE_ID)
            .and_then(|attachment| attachment.downcast::<ClientInfo>().ok())
            .expect("the message came without its client");
        assert_eq!(*sender, client());
        assert!(manager.try_claim(Some(CLIENT_MESSAGE_ID)).is_none());

        // Once the callback is gone, the messages are logged again.
        manager.set_register(CLIENT_MESSAGE_ID, false, false);
        manager.client_message(&client(), report);
        let (id, _, _) = next(&manager, None);
        assert_eq!(id, LOGGING_ID);
        assert!(manager.try_claim(Some(LOGGING_ID)).is_none());
    }

    /// The text of a client's message is the client's to choose, so a long
    /// one is cut before it is logged. A callback receives all of it.
    #[test]
    fn a_long_client_message_is_cut_in_the_log() {
        let manager = SignalsManager::new();
        manager.set_register(LOGGING_ID, true, false);
        let logged = |text: &str| {
            let report = serialize::<String, 32>(&text.to_string()).unwrap();
            manager.client_message(&client(), report.into_bytes());
            let (id, logged, _) = next(&manager, None);
            assert_eq!(id, LOGGING_ID);
            let (_, used) = deserialize_value::<u8>(&logged).unwrap();
            let (text, _) = deserialize_value::<String>(&logged[used..]).unwrap();
            manager.release(LOGGING_ID);
            text.strip_prefix("the client 127.0.0.1:5000 (active) reported: ")
                .unwrap()
                .to_owned()
        };

        // Characters count, not bytes.
        let fits = "é".repeat(MAX_CLIENT_MESSAGE);
        assert_eq!(logged(&fits), fits);
        let long = "é".repeat(100_000);
        let shown = logged(&long);
        assert_eq!(shown.chars().count(), MAX_CLIENT_MESSAGE);
        assert_eq!(shown, format!("{}…", &fits[..fits.len() - 2]));

        manager.set_register(CLIENT_MESSAGE_ID, true, false);
        let report = serialize::<String, 32>(&long).unwrap().into_bytes();
        manager.client_message(&client(), report.clone());
        let (id, delivered, _) = next(&manager, None);
        assert_eq!((id, delivered), (CLIENT_MESSAGE_ID, report));
    }

    /// Queue mode survives a disconnect: changes after the reconnect are all
    /// delivered in order, not coalesced like single mode.
    #[test]
    fn reset_keeps_queue_mode() {
        let manager = SignalsManager::new();
        manager.set_register(24, true, false);
        manager.set_to_queue(24);
        manager.set(24, b("lost on disconnect"));
        manager.reset();

        manager.set(24, b("first"));
        manager.set(24, b("second"));
        let (id, value, _) = next(&manager, None);
        assert_eq!((id, value), (24, b("first")));
        let (id, value, _) = next(&manager, Some(24));
        assert_eq!((id, value), (24, b("second")));
        assert!(manager.values.lock().get(Some(24)).is_none());
    }

    #[test]
    fn unregistering_keeps_queue_mode() {
        let manager = SignalsManager::new();
        manager.set_register(25, true, false);
        manager.set_to_queue(25);
        manager.set(25, b("dropped"));
        manager.set_register(25, false, false);
        manager.set_register(25, true, false);

        manager.set(25, b("first"));
        manager.set(25, b("second"));
        let (id, value, _) = next(&manager, None);
        assert_eq!((id, value), (25, b("first")));
        let (id, value, _) = next(&manager, Some(25));
        assert_eq!((id, value), (25, b("second")));
    }

    /// `get` meets a scheduled id that is no longer registered only if the
    /// schedule and the registrations drift apart; it then drops the pending
    /// changes and still keeps queue mode.
    #[test]
    fn a_scheduled_id_without_registration_keeps_queue_mode() {
        let manager = SignalsManager::new();
        manager.set_register(27, true, false);
        manager.set_to_queue(27);
        manager.set(27, b("dropped"));
        manager.values.lock().registered.remove(&27);
        assert!(manager.try_claim(None).is_none());

        manager.set_register(27, true, false);
        manager.set(27, b("first"));
        manager.set(27, b("second"));
        let (id, value, _) = next(&manager, None);
        assert_eq!((id, value), (27, b("first")));
        let (id, value, _) = next(&manager, Some(27));
        assert_eq!((id, value), (27, b("second")));
    }

    #[test]
    fn server_events_and_persistent_ids_stay_queued() {
        let manager = SignalsManager::new();
        manager.set_register(LOGGING_ID, true, false);
        manager.set_register(30, true, false);
        manager.set_persistent(30);
        manager.set(LOGGING_ID, b("log 1"));
        manager.set(LOGGING_ID, b("log 2"));
        manager.set(30, b("event 1"));
        manager.set(30, b("event 2"));
        manager.set_to_single(LOGGING_ID);
        manager.set_to_single(30);

        let mut delivered = Vec::new();
        let mut last = None;
        while let Some((id, value, _)) = manager.try_claim(last) {
            delivered.push((id, value));
            last = Some(id);
        }
        assert_eq!(
            delivered,
            [
                (LOGGING_ID, b("log 1")),
                (LOGGING_ID, b("log 2")),
                (30, b("event 1")),
                (30, b("event 2")),
            ]
        );
    }

    /// A client streaming changes to a value whose callback is still running (a
    /// slider drag) must not grow the schedule: the changes coalesce into one
    /// pending delivery, so they hold one slot, or every `get` by every worker
    /// would walk past the backlog.
    #[test]
    fn coalesced_changes_hold_one_scheduling_slot() {
        let manager = SignalsManager::new();
        manager.set_register(23, true, false);

        manager.set(23, b("first"));
        assert_eq!(next(&manager, None).0, 23);
        for i in 0..100 {
            manager.set(23, b(&i.to_string()));
        }
        assert_eq!(manager.values.lock().indexes, [23]);

        let (id, value, _) = next(&manager, Some(23));
        assert_eq!((id, value), (23, b("99")));
        assert!(manager.values.lock().indexes.is_empty());
    }

    /// Pins the delivery order across ids: oldest pending change first, every
    /// queued change in its own arrival slot, and a coalesced change in the slot
    /// of its first unconsumed set.
    #[test]
    fn changes_are_delivered_in_arrival_order_across_ids() {
        let manager = SignalsManager::new();
        for id in [24, 25, 26] {
            manager.set_register(id, true, false);
        }
        manager.set_to_queue(24);
        manager.set_to_queue(26);

        manager.set(24, b("a1"));
        manager.set(25, b("s1"));
        manager.set(24, b("a2"));
        manager.set(26, b("c1"));
        manager.set(25, b("s2"));

        let mut delivered = Vec::new();
        let mut last = None;
        while let Some((id, value, _)) = manager.values.lock().get(last) {
            delivered.push(value);
            last = Some(id);
        }
        assert_eq!(delivered, [b("a1"), b("s2"), b("a2"), b("c1")]);
    }

    /// An attachment lives as long as the callbacks of its change run: it is
    /// there for them, and gone once the id is passed back, whether or not a
    /// callback looked at it.
    #[test]
    fn an_attachment_lives_until_its_change_is_delivered() {
        let manager = SignalsManager::new();
        manager.set_register(40, true, false);
        manager.set_to_queue(40);
        let (first, second) = (Arc::new(1_u32), Arc::new(2_u32));
        let value = |manager: &SignalsManager| {
            manager
                .attachment(40)
                .and_then(|attachment| attachment.downcast::<u32>().ok())
                .map(|value| *value)
        };

        manager.set_attached(40, b("first"), first.clone());
        manager.set(40, b("plain"));
        manager.set_attached(40, b("second"), second.clone());
        assert_eq!(value(&manager), None, "nothing is delivered yet");

        assert_eq!(next(&manager, None).1, b("first"));
        assert_eq!(value(&manager), Some(1));
        assert_eq!(next(&manager, Some(40)).1, b("plain"));
        assert_eq!(value(&manager), None);
        assert_eq!(Arc::strong_count(&first), 1, "released without being read");
        assert_eq!(next(&manager, Some(40)).1, b("second"));
        assert_eq!(value(&manager), Some(2));
        manager.release(40);
        assert_eq!(value(&manager), None);
        assert_eq!(Arc::strong_count(&second), 1);

        // A change nobody takes releases its attachment as well.
        manager.set_attached(40, b("dropped"), first.clone());
        manager.set_register(40, false, false);
        assert_eq!(Arc::strong_count(&first), 1);
        manager.set_attached(40, b("unregistered"), first.clone());
        assert_eq!(Arc::strong_count(&first), 1);

        // A worker that comes back to closed signals ends its delivery too.
        manager.set_register(40, true, false);
        manager.set_attached(40, b("closing"), first.clone());
        assert_eq!(next(&manager, None).1, b("closing"));
        manager.close();
        assert!(matches!(manager.claim(Some(40), None), Claim::Closed));
        assert_eq!(Arc::strong_count(&first), 1);
    }

    fn claim_ready(manager: &SignalsManager, deadline: Option<Instant>) -> (u64, Bytes) {
        match manager.claim(None, deadline) {
            Claim::Ready(id, value, _) => (id, value),
            Claim::TimedOut => panic!("claim timed out"),
            Claim::Closed => panic!("signals closed"),
        }
    }

    #[test]
    fn claim_times_out_without_changes() {
        let manager = SignalsManager::new();
        manager.set_register(30, true, false);

        let start = Instant::now();
        let result = manager.claim(None, Some(start + Duration::from_millis(50)));
        assert!(matches!(result, Claim::TimedOut));
        assert!(start.elapsed() >= Duration::from_millis(50));
        assert!(start.elapsed() < Duration::from_secs(5));

        // A past deadline still claims a change that is already pending.
        manager.set(30, b("ready"));
        let (id, value) = claim_ready(&manager, Some(Instant::now()));
        assert_eq!((id, value), (30, b("ready")));
    }

    /// A claimed id is held until it is passed back, so a second change for
    /// the same state cannot be handed to another consumer.
    #[test]
    fn claim_holds_the_id_until_it_is_passed_back() {
        let manager = SignalsManager::new();
        manager.set_register(31, true, false);

        manager.set(31, b("first"));
        assert_eq!(claim_ready(&manager, None).0, 31);
        manager.set(31, b("second"));
        assert!(matches!(
            manager.claim(None, Some(Instant::now())),
            Claim::TimedOut
        ));

        manager.release(31);
        assert_eq!(
            claim_ready(&manager, Some(Instant::now())),
            (31, b("second"))
        );

        // Passing the id back to `claim` releases it in the same step.
        manager.set(31, b("third"));
        assert!(matches!(
            manager.claim(Some(31), Some(Instant::now())),
            Claim::Ready(31, value, None) if value == b("third")
        ));
    }

    /// Two changes that arrive before any waiter wakes notify only once. The
    /// waiter that claims the first must pass the wake-up on, or the second
    /// waits until the first callback has finished.
    #[test]
    fn every_waiter_receives_a_ready_id() {
        if crate::test_support::isolated() {
            return;
        }
        let manager = SignalsManager::new();
        manager.set_register(33, true, false);
        manager.set_register(34, true, false);

        let (sender, receiver) = mpsc::channel();
        for deadline in [None, Some(Instant::now() + Duration::from_secs(5))] {
            let waiter = manager.clone();
            let sender = sender.clone();
            // Each waiter keeps its claim, like one that is still running a callback.
            thread::spawn(move || {
                if let Claim::Ready(id, _, _) = waiter.claim(None, deadline) {
                    let _ = sender.send(id);
                }
            });
        }
        thread::sleep(Duration::from_millis(50));
        manager.set(33, b("a"));
        manager.set(34, b("b"));

        let mut ids = [
            receiver.recv_timeout(Duration::from_secs(2)).unwrap(),
            receiver.recv_timeout(Duration::from_secs(2)).unwrap(),
        ];
        ids.sort_unstable();
        assert_eq!(ids, [33, 34]);
        manager.close();
    }

    fn next(manager: &SignalsManager, last: Option<u64>) -> (u64, Bytes, Option<Bytes>) {
        manager
            .values
            .lock()
            .get(last)
            .expect("expected a pending change")
    }

    fn b(value: &str) -> Bytes {
        Bytes::copy_from_slice(value.as_bytes())
    }
}
