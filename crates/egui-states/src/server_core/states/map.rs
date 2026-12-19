use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use bytes::Bytes;

use crate::protocol::collections::{MapHeader, serialize_replacement};
use crate::protocol::{FastVec, ServerHeader, check_value_size, serialize};
use crate::server_core::net::sender::MessageSender;
use crate::server_core::passive::{
    Cursor, Item, Kind, Mirror, PassiveSync, StateSlot, Turn, copy_item, take_whole_captured,
};
use crate::server_core::server::SyncTrait;

pub(crate) struct ValueMap {
    // #[cfg_attr(not(feature = "python"), allow(dead_code))]
    pub(crate) name: String,
    id: u64,
    type_id: u32,
    map: RwLock<HashMap<Bytes, Bytes>>,
    /// The bytes of the keys and values together, changed under the map's
    /// lock; kept only when the server admits passive clients.
    size: AtomicUsize,
    sender: MessageSender,
    connected: Arc<AtomicBool>,
    mirror: Mirror,
}

impl ValueMap {
    /// A collection whose changes `mirror` reports to the passive clients.
    pub(crate) fn mirrored(
        name: String,
        id: u64,
        type_id: u32,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
        mirror: Mirror,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            id,
            type_id,
            map: RwLock::new(HashMap::new()),
            size: AtomicUsize::new(0),
            sender,
            connected,
            mirror,
        })
    }

    /// Serializes a whole-map replacement, split into frame-sized messages.
    fn serialize_all(&self, map: &HashMap<Bytes, Bytes>) -> Result<Vec<FastVec<32>>, &'static str> {
        serialize_replacement(
            map.iter(),
            |(key, value)| key.len() + value.len(),
            |message, (key, value)| {
                message.extend_from_slice(key);
                message.extend_from_slice(value);
            },
            |part, count, size| {
                ServerHeader::ValueMap(self.id, self.type_id, MapHeader::part(part, count), size)
            },
        )
    }

    fn send_all(&self, messages: Vec<FastVec<32>>) {
        for message in messages {
            self.sender.send(message);
        }
    }

    /// The encoded size of the map after a change of `change` bytes: its
    /// keys and values and a few bytes of framing each. Called under the
    /// map's lock.
    fn resized(&self, map: &HashMap<Bytes, Bytes>, change: isize) -> usize {
        let size = self
            .size
            .load(Ordering::Relaxed)
            .saturating_add_signed(change);
        self.size.store(size, Ordering::Relaxed);
        size + 8 * map.len()
    }

    /// Builds the message of an item change when the active client is
    /// connected or a passive client is registered. Called under the map's
    /// lock before the change is stored, so a failure stores nothing.
    fn item_message<E>(&self, build: impl FnOnce() -> Result<FastVec<32>, E>) -> Result<Item, E> {
        let connected = self.connected.load(Ordering::Acquire);
        // Without passive clients the message goes out at once, before the
        // change is stored, as it always did: nothing else needs it.
        if !self.mirror.exists() {
            if connected {
                self.sender.send(build()?);
            }
            return Ok(Item {
                message: None,
                connected,
            });
        }
        let message = match connected || self.mirror.wants_encoding() {
            true => Some(build()?),
            false => None,
        };
        Ok(Item { message, connected })
    }

    /// Sends a stored item change, as `ValueList` does; called under the
    /// map's lock, so the order is the map's.
    fn item_changed(&self, item: Item, size: Option<usize>) {
        if let Some(size) = size {
            self.mirror
                .item(|| item.message.as_ref().map(copy_item), size);
        }
        if let Some(message) = item.message.filter(|_| item.connected) {
            self.sender.send(message);
        }
    }

    pub(crate) fn set(&self, map: HashMap<Bytes, Bytes>) -> Result<(), String> {
        // the limit applies to single items, not to the whole map
        for (key, value) in map.iter() {
            check_value_size(&self.name, key.len() + value.len())?;
        }

        let mut w = self.map.write();

        if self.connected.load(Ordering::Acquire) {
            self.send_all(self.serialize_all(&map)?);
        }

        if self.mirror.exists() {
            let size = map.iter().map(|(key, value)| key.len() + value.len()).sum();
            self.size.store(size, Ordering::Relaxed);
        }
        *w = map;
        // A whole map is sent as a snapshot.
        self.mirror.full();
        Ok(())
    }

    pub(crate) fn get(&self) -> HashMap<Bytes, Bytes> {
        self.map.read().clone()
    }

    pub(crate) fn set_item(&self, key: Bytes, value: Bytes) -> Result<(), String> {
        check_value_size(&self.name, key.len() + value.len())?;

        let mut w = self.map.write();

        let item = self.item_message(|| {
            let header = ServerHeader::ValueMap(
                self.id,
                self.type_id,
                MapHeader::Set,
                (key.len() + value.len()) as u32,
            );
            let mut data = serialize(&header).map_err(|_| "Failed to serialize header")?;
            data.extend_from_slice(&key);
            data.extend_from_slice(&value);
            Ok::<_, &'static str>(data)
        })?;

        let change = match w.get_mut(&key) {
            Some(v) => {
                let change = value.len() as isize - v.len() as isize;
                *v = value;
                change
            }
            None => {
                let change = (key.len() + value.len()) as isize;
                w.insert(key, value);
                change
            }
        };
        let size = self.mirror.exists().then(|| self.resized(&w, change));
        self.item_changed(item, size);
        Ok(())
    }

    pub(crate) fn get_item(&self, key: &Bytes) -> Option<Bytes> {
        self.map.read().get(key).cloned()
    }

    pub(crate) fn remove_item(&self, key: &Bytes) -> Result<Option<Bytes>, ()> {
        let mut w = self.map.write();
        let old = match w.remove(key) {
            Some(v) => v,
            None => return Ok(None),
        };

        let item = self.item_message(|| {
            let header =
                ServerHeader::ValueMap(self.id, self.type_id, MapHeader::Remove, key.len() as u32);
            let mut data = serialize(&header)?;
            data.extend_from_slice(key);
            Ok::<_, ()>(data)
        })?;
        let size = self
            .mirror
            .exists()
            .then(|| self.resized(&w, -((key.len() + old.len()) as isize)));
        self.item_changed(item, size);

        drop(w);
        Ok(Some(old))
    }

    pub(crate) fn len(&self) -> usize {
        self.map.read().len()
    }
}

/// A whole set is a snapshot; a change of one item is queued, as the
/// active client gets it.
impl PassiveSync for ValueMap {
    fn kind(&self) -> Kind {
        Kind::Whole
    }

    fn take(&self, slot: &StateSlot, cursor: &mut Cursor, out: &mut Turn) -> Result<bool, ()> {
        // The items are cloned under the lock, which only counts up their
        // references, and encoded after it.
        take_whole_captured(
            slot,
            cursor,
            || self.map.try_read(),
            |r| HashMap::<Bytes, Bytes>::clone(r),
            |map| {
                let messages = self.serialize_all(&map).map_err(|_| ())?;
                Ok(messages.into_iter().map(|m| (m.into(), false)).collect())
            },
            out,
        )
    }
}

impl SyncTrait for ValueMap {
    fn sync(&self) -> Result<(), ()> {
        let r = self.map.read();
        self.send_all(self.serialize_all(&r).map_err(|_| ())?);
        Ok(())
    }
}
