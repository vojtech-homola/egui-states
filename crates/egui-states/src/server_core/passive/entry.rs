//! What a passive connection still has to receive of one state, and the
//! rules every producer's mark applies to it.

use std::collections::VecDeque;

use crate::hashing::{NoHashMap, NoHashSet};
use crate::server_core::passive::{
    ITEM_QUEUE_LIMIT, KEY_SLACK, QUEUE_BYTES_FLOOR, TAKE_CONTROL_LIMIT, TAKE_QUEUE_BYTES,
    TAKE_QUEUE_LEN, UPDATE_QUEUE_LIMIT, Update, update_len,
};

/// Why an entry gave up its queue for a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fallback {
    /// More queued updates than `UPDATE_QUEUE_LIMIT`, or `ITEM_QUEUE_LIMIT`
    /// item changes of a collection.
    Count,
    /// The queued updates reached the state's size.
    Bytes,
    /// A pending base is far larger than the state has become.
    StaleBase,
    /// A keyed entry tracks too many keys, or its keys together queue or
    /// hold too much.
    Collapse,
    /// More take controls than `TAKE_CONTROL_LIMIT`.
    ControlLimit,
    /// The producer did not encode its change: no passive client was
    /// registered when it checked, or the change needs stored data (a set
    /// that keeps the stored header, a forced update without a header).
    Gap,
}

#[cfg(any(test, feature = "bench"))]
impl Fallback {
    /// Every reason, in the order the counters keep them.
    pub(crate) const ALL: [Self; 6] = [
        Self::Count,
        Self::Bytes,
        Self::StaleBase,
        Self::Collapse,
        Self::ControlLimit,
        Self::Gap,
    ];
}

/// The shape of a state's entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The state is sent as a whole: Value, Static, Vec, Map, Image, Data.
    Whole,
    /// The state is sent per key: ImageMulti, DataMulti.
    Keyed,
    /// The state sends takes: ValueTake, DataTake, DataMultiTake.
    Takes,
}

/// What a passive connection still has to receive of one state.
pub(crate) enum Entry {
    Whole(Whole),
    Keyed(Keyed),
    Takes(Takes),
}

impl Entry {
    /// An entry that asks for everything: a new connection starts with it.
    pub(super) fn new(kind: Kind) -> Self {
        match kind {
            Kind::Whole => Self::Whole(Whole::flagged()),
            Kind::Keyed => Self::Keyed(Keyed {
                all: true,
                ..Keyed::default()
            }),
            Kind::Takes => Self::Takes(Takes {
                full: true,
                ..Takes::default()
            }),
        }
    }

    /// Whether the connection is owed anything of the state.
    pub(crate) fn has_work(&self) -> bool {
        match self {
            Self::Whole(whole) => whole.has_work(),
            Self::Keyed(keyed) => keyed.all || !keyed.order.is_empty(),
            Self::Takes(takes) => takes.has_work(),
        }
    }

    /// The bytes the entry holds for the connection.
    pub(crate) fn pending(&self) -> usize {
        match self {
            Self::Whole(whole) => whole.pending(),
            Self::Keyed(keyed) => keyed.queued + keyed.based,
            Self::Takes(takes) => takes.bytes,
        }
    }

    /// Asks for the whole state: its content, a reset and every present key
    /// of a keyed state, or a new round of a take state.
    pub(crate) fn flag(&mut self) -> Option<Fallback> {
        match self {
            Self::Whole(whole) => whole.flag(),
            Self::Keyed(keyed) => keyed.collapse(),
            Self::Takes(takes) => takes.flag(),
        }
        None
    }

    /// A set of the whole state: `base` describes all of it, or `None` when
    /// the producer did not encode it.
    pub(crate) fn base(&mut self, base: Option<&Update>) -> Option<Fallback> {
        let Self::Whole(whole) = self else {
            return self.flag();
        };
        match base {
            Some(base) => {
                whole.set_base(base);
                None
            }
            None => {
                whole.flag();
                Some(Fallback::Gap)
            }
        }
    }

    /// A partial change of the whole state, queued after what the entry
    /// holds; `full_size` is the state's encoded size after the change.
    pub(crate) fn update(&mut self, update: Option<&Update>, full_size: usize) -> Option<Fallback> {
        self.push(update, full_size, UPDATE_QUEUE_LIMIT)
    }

    /// A change of one item of a collection, queued like an update, but
    /// only [`ITEM_QUEUE_LIMIT`] of them: a burst of item changes falls back
    /// to one snapshot, which merges it.
    pub(crate) fn item(&mut self, update: Option<&Update>, full_size: usize) -> Option<Fallback> {
        self.push(update, full_size, ITEM_QUEUE_LIMIT)
    }

    fn push(
        &mut self,
        update: Option<&Update>,
        full_size: usize,
        limit: usize,
    ) -> Option<Fallback> {
        let Self::Whole(whole) = self else {
            return self.flag();
        };
        match update {
            Some(update) => whole.push(update, full_size, limit),
            None => {
                whole.flag();
                Some(Fallback::Gap)
            }
        }
    }

    /// `key` of a keyed state changed as `change` says, with the sizes the
    /// producer read under its storage lock.
    pub(crate) fn key(&mut self, key: u32, change: KeyChange, size: KeyedSize) -> Option<Fallback> {
        let Self::Keyed(keyed) = self else {
            return self.flag();
        };
        keyed.change(key, change, size)
    }

    /// A take of `key`; `cached` when the producer also cached it.
    pub(crate) fn take(
        &mut self,
        key: u32,
        take: Option<&Update>,
        cached: bool,
    ) -> Option<Fallback> {
        let Self::Takes(takes) = self else {
            return self.flag();
        };
        takes.take(key, take, cached)
    }

    /// A removal or a reset of a take state.
    pub(crate) fn take_control(
        &mut self,
        control: TakeControl,
        message: Option<&Update>,
    ) -> Option<Fallback> {
        let Self::Takes(takes) = self else {
            return self.flag();
        };
        takes.control(control, message)
    }

    /// Whether the entry waits for a snapshot of the whole state: its
    /// content, a reset and every key, or a new round.
    pub(crate) fn is_full(&self) -> bool {
        match self {
            Self::Whole(whole) => whole.full,
            Self::Keyed(keyed) => keyed.all,
            Self::Takes(takes) => takes.full,
        }
    }

    /// The room of a keyed entry's backing stores: of its table of keys
    /// and of their order.
    #[cfg(test)]
    pub(crate) fn key_capacity(&self) -> (usize, usize) {
        match self {
            Self::Keyed(keyed) => (keyed.keys.capacity(), keyed.order.capacity()),
            _ => (0, 0),
        }
    }

    /// The keys owed, in the order they are served.
    #[cfg(test)]
    pub(crate) fn flagged_keys(&self) -> Vec<u32> {
        match self {
            Self::Keyed(keyed) => keyed.order.iter().copied().collect(),
            _ => Vec::new(),
        }
    }

    /// The updates queued after the base, oldest first.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        match self {
            Self::Whole(whole) => whole.queue.len(),
            Self::Keyed(keyed) => keyed.keys.values().map(|whole| whole.queue.len()).sum(),
            Self::Takes(takes) => takes.queue.len(),
        }
    }

    /// Whether a base is pending.
    #[cfg(test)]
    pub(crate) fn has_base(&self) -> bool {
        match self {
            Self::Whole(whole) => whole.base.is_some(),
            Self::Keyed(keyed) => keyed.keys.values().any(|whole| whole.base.is_some()),
            Self::Takes(_) => false,
        }
    }
}

/// How a keyed producer changed a key.
#[derive(Clone, Copy)]
pub(crate) enum KeyChange<'a> {
    /// The key's content or its removal is owed.
    Full,
    /// A set of the whole key.
    Base(Option<&'a Update>),
    /// A partial change of the key.
    Update(Option<&'a Update>),
}

/// What a keyed producer knows under its storage lock after its change.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct KeyedSize {
    /// The encoded size of the changed key; 0 when it was removed.
    pub(crate) key: usize,
    /// The encoded size of the whole state.
    pub(crate) state: usize,
    /// The number of keys the state holds.
    pub(crate) keys: usize,
}

/// Updates the running `total` of a keyed state whose changed key went from
/// `before` to `after` bytes, and gives the sizes its mark needs.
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

/// The entry of a state sent as a whole, or of one key of a keyed state.
#[derive(Default)]
pub(crate) struct Whole {
    /// The connection needs a snapshot of the content.
    pub(super) full: bool,
    /// A shared encoding of the whole content.
    pub(super) base: Option<Update>,
    pub(super) base_bytes: usize,
    /// Partial changes after the base, oldest first.
    pub(super) queue: VecDeque<Update>,
    /// The bytes of `queue`.
    pub(super) bytes: usize,
}

impl Whole {
    pub(super) fn flagged() -> Self {
        Self {
            full: true,
            ..Self::default()
        }
    }

    pub(super) fn has_work(&self) -> bool {
        self.full || self.base.is_some() || !self.queue.is_empty()
    }

    fn pending(&self) -> usize {
        self.base_bytes + self.bytes
    }

    fn flag(&mut self) {
        self.full = true;
        self.base = None;
        self.base_bytes = 0;
        self.queue.clear();
        self.bytes = 0;
    }

    /// A newer base replaces a pending one and everything queued before it.
    fn set_base(&mut self, base: &Update) {
        self.full = false;
        self.base_bytes = update_len(base);
        self.base = Some(base.clone());
        self.queue.clear();
        self.bytes = 0;
    }

    /// Queues `update` unless a snapshot is owed anyway, then falls back to
    /// a snapshot when the queue holds more than `count` updates or too many
    /// bytes.
    fn push(&mut self, update: &Update, full_size: usize, count: usize) -> Option<Fallback> {
        if self.full {
            return None;
        }
        self.bytes += update_len(update);
        self.queue.push_back(update.clone());
        let limit = full_size.max(QUEUE_BYTES_FLOOR);
        let fallback = if self.queue.len() > count {
            Fallback::Count
        } else if self.bytes >= limit {
            Fallback::Bytes
        } else if self.base_bytes > 2 * limit {
            Fallback::StaleBase
        } else {
            return None;
        };
        self.flag();
        Some(fallback)
    }

    /// Moves the base and the queue out, in the order they go on the wire.
    pub(super) fn take_queued(&mut self) -> impl Iterator<Item = Update> + use<> {
        self.base_bytes = 0;
        self.bytes = 0;
        self.base
            .take()
            .into_iter()
            .chain(std::mem::take(&mut self.queue))
    }
}

/// Keys an empty keyed entry keeps room for; a larger backing store, left
/// by a state that once held many keys, is freed.
const KEPT_KEYS: usize = 64;

/// The entry of a keyed state.
#[derive(Default)]
pub(crate) struct Keyed {
    /// The connection needs a reset followed by every present key.
    pub(super) all: bool,
    /// The keys owed, each with what it is owed.
    pub(super) keys: NoHashMap<u32, Whole>,
    /// `keys`, in the order they are served: the order the state's active
    /// synchronization sends them in, then the order they were changed.
    pub(super) order: VecDeque<u32>,
    /// The bytes the keys' queues hold together.
    pub(super) queued: usize,
    /// The bytes the keys' bases hold together.
    pub(super) based: usize,
}

impl Keyed {
    /// Asks for a reset followed by every present key.
    fn collapse(&mut self) {
        self.all = true;
        self.keys.clear();
        self.order.clear();
        self.queued = 0;
        self.based = 0;
        self.release();
    }

    /// Frees the backing stores of an empty entry when they are far larger
    /// than [`KEPT_KEYS`]: each connection would otherwise keep a table
    /// sized for the most keys the state ever had owed at once.
    fn release(&mut self) {
        if self.keys.capacity() > KEPT_KEYS {
            self.keys = NoHashMap::default();
        }
        if self.order.capacity() > KEPT_KEYS {
            self.order = VecDeque::new();
        }
    }

    fn change(&mut self, key: u32, change: KeyChange, size: KeyedSize) -> Option<Fallback> {
        // The expansion of `all` reads the storage, so it holds this change.
        if self.all {
            return None;
        }
        let whole = self.keys.entry(key).or_insert_with(|| {
            self.order.push_back(key);
            Whole::default()
        });
        let before = (whole.bytes, whole.base_bytes);
        let fallback = match change {
            KeyChange::Full => {
                whole.flag();
                None
            }
            KeyChange::Base(Some(base)) => {
                whole.set_base(base);
                None
            }
            KeyChange::Update(Some(update)) => whole.push(update, size.key, UPDATE_QUEUE_LIMIT),
            KeyChange::Base(None) | KeyChange::Update(None) => {
                whole.flag();
                Some(Fallback::Gap)
            }
        };
        self.queued = self.queued - before.0 + whole.bytes;
        self.based = self.based - before.1 + whole.base_bytes;
        let limit = size.state.max(QUEUE_BYTES_FLOOR);
        if self.keys.len() > 2 * size.keys + KEY_SLACK
            || self.queued >= limit
            || self.based > 2 * limit
        {
            self.collapse();
            return Some(Fallback::Collapse);
        }
        fallback
    }

    /// Takes the next key owed out of the entry.
    pub(super) fn pop(&mut self) -> Option<(u32, Whole)> {
        let key = self.order.pop_front()?;
        let whole = self.keys.remove(&key)?;
        self.queued -= whole.bytes;
        self.based -= whole.base_bytes;
        if self.order.is_empty() {
            self.release();
        }
        Some((key, whole))
    }

    /// Puts a key back at the front, for the next turn.
    pub(super) fn push_front(&mut self, key: u32, whole: Whole) {
        self.queued += whole.bytes;
        self.based += whole.base_bytes;
        self.keys.insert(key, whole);
        self.order.push_front(key);
    }
}

/// An item of a take state's queue.
pub(super) enum TakeItem {
    /// A take message, cached or not, with its size.
    Take(Update, usize),
    /// A `Remove(key)` or a `Reset`.
    Control(Update),
}

/// The entry of a take state.
///
/// The messages of a take state reach the connection in rounds: a round
/// starts with a snapshot of the cache taken under the cache lock, followed
/// by every take and control applied under that lock afterwards, in that
/// order, minus the oldest takes the queue's bounds dropped. A new round
/// starts only when the entry is flagged again.
#[derive(Default)]
pub(crate) struct Takes {
    /// A new round is owed: the cache's snapshot.
    pub(super) full: bool,
    /// Cached keys of a `DataMultiTake` still to send after its reset, one
    /// per turn, in the cache's order.
    pub(super) cached: VecDeque<u32>,
    /// The keys of `cached` still owed; a key leaves it when a newer take or
    /// a removal of it supersedes the cached one.
    pub(super) owed: NoHashSet<u32>,
    pub(super) queue: VecDeque<TakeItem>,
    /// The `Take` items of `queue`.
    takes: usize,
    /// The `Control` items of `queue`.
    controls: usize,
    /// The bytes of the `Take` items of `queue`.
    pub(super) bytes: usize,
}

impl Takes {
    fn has_work(&self) -> bool {
        self.full || !self.owed.is_empty() || !self.queue.is_empty()
    }

    /// Starts a new round.
    fn flag(&mut self) {
        self.full = true;
        self.clear();
    }

    fn clear(&mut self) {
        self.queue.clear();
        self.cached.clear();
        self.owed.clear();
        self.takes = 0;
        self.controls = 0;
        self.bytes = 0;
    }

    fn take(&mut self, key: u32, take: Option<&Update>, cached: bool) -> Option<Fallback> {
        // A newer take of the key supersedes the cached one still owed.
        self.owed.remove(&key);
        match take {
            // A cached take is in the cache the snapshot reads; an uncached
            // one happened before the snapshot.
            _ if self.full => None,
            Some(take) => {
                let len = update_len(take);
                self.queue.push_back(TakeItem::Take(take.clone(), len));
                self.takes += 1;
                self.bytes += len;
                while (self.takes > TAKE_QUEUE_LEN || self.bytes > TAKE_QUEUE_BYTES)
                    && self.takes > 1
                {
                    self.drop_oldest_take();
                }
                None
            }
            // An event the producer did not encode is lost.
            None if !cached => None,
            // The cached take reaches the connection through the snapshot.
            None => {
                self.flag();
                Some(Fallback::Gap)
            }
        }
    }

    fn drop_oldest_take(&mut self) {
        let Some(index) = self
            .queue
            .iter()
            .position(|item| matches!(item, TakeItem::Take(..)))
        else {
            return;
        };
        if let Some(TakeItem::Take(_, len)) = self.queue.remove(index) {
            self.takes -= 1;
            self.bytes -= len;
        }
    }

    fn control(&mut self, control: TakeControl, message: Option<&Update>) -> Option<Fallback> {
        if self.full {
            // The snapshot reads the cache after the removal or reset.
            return None;
        }
        let Some(message) = message else {
            self.flag();
            return Some(Fallback::Gap);
        };
        match control {
            TakeControl::Remove(key) => {
                self.owed.remove(&key);
            }
            // Everything before a reset is superseded on the client.
            TakeControl::Reset => self.clear(),
        }
        if self.controls == TAKE_CONTROL_LIMIT {
            self.flag();
            return Some(Fallback::ControlLimit);
        }
        self.queue.push_back(TakeItem::Control(message.clone()));
        self.controls += 1;
        None
    }

    /// Moves out the leading controls and then one take, or the whole queue
    /// with `all`, in order.
    pub(super) fn drain(&mut self, all: bool) -> Vec<Update> {
        let mut items = Vec::new();
        while let Some(item) = self.queue.pop_front() {
            match item {
                TakeItem::Control(message) => {
                    self.controls -= 1;
                    items.push(message);
                }
                TakeItem::Take(take, len) => {
                    self.takes -= 1;
                    self.bytes -= len;
                    items.push(take);
                    if !all {
                        break;
                    }
                }
            }
        }
        items
    }

    /// The next cached key still owed.
    pub(super) fn next_cached(&mut self) -> Option<u32> {
        while let Some(key) = self.cached.pop_front() {
            if self.owed.remove(&key) {
                return Some(key);
            }
        }
        None
    }

    /// Starts a round: the cached keys of the snapshot are owed.
    pub(super) fn start_round(&mut self, keys: impl IntoIterator<Item = u32>) {
        self.full = false;
        self.clear();
        for key in keys {
            if self.owed.insert(key) {
                self.cached.push_back(key);
            }
        }
    }
}
