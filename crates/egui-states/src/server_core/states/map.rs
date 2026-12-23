use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;

use crate::protocol::collections::{MapHeader, serialize_replacement};
use crate::protocol::{FastVec, ServerHeader, check_value_size, serialize};
use crate::server_core::net::sender::MessageSender;
use crate::server_core::passive::log::{collection_limit, entry_cost};
use crate::server_core::passive::{
    Capture, Change, Cursor, Kind, Log, Mirror, PassiveSync, Position, StateSlot, Turn,
    take_whole_captured,
};
use crate::server_core::server::SyncTrait;

#[derive(Default)]
struct Map {
    values: HashMap<Bytes, Bytes>,
    /// Bytes of all keys and values, kept only for a server that admits
    /// viewers.
    bytes: usize,
    log: Log<MapChange>,
}

/// A key with its new value, `None` when it was removed.
#[derive(Clone)]
struct MapChange(Bytes, Option<Bytes>);

impl Change for MapChange {
    fn cost(&self) -> usize {
        match &self.1 {
            Some(value) => entry_cost(&[&self.0, value]),
            None => entry_cost(&[&self.0]),
        }
    }

    fn replaces(&self, previous: &Self) -> bool {
        self.0 == previous.0
    }
}

/// What a viewer needs to get the current map.
enum MapUpdate {
    All(HashMap<Bytes, Bytes>),
    Changes(Vec<MapChange>),
}

impl Map {
    /// Whether to log a change: a viewer is there, and the map is not so small
    /// that it costs no more than its changes.
    fn logs(&self, mirror: &Mirror) -> bool {
        mirror.wants_encoding() && (self.values.len() > 256 || self.bytes > 8192)
    }

    /// Tells the viewers of a change of one key, `None` when it is not logged.
    /// Called under the write lock, once `bytes` includes the change.
    fn changed(&mut self, mirror: &Mirror, change: Option<MapChange>) {
        let seq = mirror.changed();
        match change {
            Some(change) => {
                let limit = collection_limit(self.bytes, self.values.len());
                self.log.push(seq, change, limit);
            }
            None => self.log.clear(seq),
        }
    }

    fn capture(&self, pos: Position) -> Capture<MapUpdate> {
        match self.log.after(pos.seq) {
            Some(changes) => Capture::changes(MapUpdate::Changes(changes.cloned().collect())),
            None => Capture::snapshot(MapUpdate::All(self.values.clone())),
        }
    }
}

/// The last change of each key, the only one that counts.
fn latest(changes: Vec<MapChange>) -> HashMap<Bytes, Option<Bytes>> {
    changes
        .into_iter()
        .map(|MapChange(key, value)| (key, value))
        .collect()
}

pub(crate) struct ValueMap {
    // #[cfg_attr(not(feature = "python"), allow(dead_code))]
    pub(crate) name: String,
    id: u64,
    type_id: u32,
    map: RwLock<Map>,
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
            map: RwLock::default(),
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

    pub(crate) fn set(&self, map: HashMap<Bytes, Bytes>) -> Result<(), String> {
        // the limit applies to single items, not to the whole map
        for (key, value) in map.iter() {
            check_value_size(&self.name, key.len() + value.len())?;
        }

        let mut w = self.map.write();

        if self.connected.load(Ordering::Acquire) {
            self.send_all(self.serialize_all(&map)?);
        }

        w.values = map;
        if self.mirror.exists() {
            w.bytes = w.values.iter().map(|(k, v)| k.len() + v.len()).sum();
            w.log.clear(self.mirror.changed());
        }
        Ok(())
    }

    pub(crate) fn get(&self) -> HashMap<Bytes, Bytes> {
        self.map.read().values.clone()
    }

    pub(crate) fn set_item(&self, key: Bytes, value: Bytes) -> Result<(), String> {
        check_value_size(&self.name, key.len() + value.len())?;

        let mut w = self.map.write();

        if self.connected.load(Ordering::Acquire) {
            let header = ServerHeader::ValueMap(
                self.id,
                self.type_id,
                MapHeader::Set,
                (key.len() + value.len()) as u32,
            );
            let mut data = serialize(&header).map_err(|_| "Failed to serialize header")?;
            data.extend_from_slice(&key);
            data.extend_from_slice(&value);
            self.sender.send(data);
        }

        if self.mirror.exists() {
            let change = w
                .logs(&self.mirror)
                .then(|| MapChange(key.clone(), Some(value.clone())));
            let key_len = key.len();
            w.bytes += key_len + value.len();
            if let Some(old) = w.values.insert(key, value) {
                w.bytes -= key_len + old.len();
            }
            w.changed(&self.mirror, change);
        } else {
            w.values.insert(key, value);
        }
        Ok(())
    }

    pub(crate) fn get_item(&self, key: &Bytes) -> Option<Bytes> {
        self.map.read().values.get(key).cloned()
    }

    pub(crate) fn remove_item(&self, key: &Bytes) -> Result<Option<Bytes>, ()> {
        let mut w = self.map.write();
        let old = match w.values.remove(key) {
            Some(v) => v,
            None => return Ok(None),
        };

        if self.connected.load(Ordering::Acquire) {
            let header =
                ServerHeader::ValueMap(self.id, self.type_id, MapHeader::Remove, key.len() as u32);
            let mut data = serialize(&header)?;
            data.extend_from_slice(key);
            self.sender.send(data);
        }

        if self.mirror.exists() {
            w.bytes -= key.len() + old.len();
            let change = w.logs(&self.mirror).then(|| MapChange(key.clone(), None));
            w.changed(&self.mirror, change);
        }
        drop(w);
        Ok(Some(old))
    }

    pub(crate) fn len(&self) -> usize {
        self.map.read().values.len()
    }
}

impl PassiveSync for ValueMap {
    fn kind(&self) -> Kind {
        Kind::Snapshot
    }
    fn take(&self, slot: &StateSlot, cursor: &mut Cursor, out: &mut Turn) -> Result<bool, ()> {
        take_whole_captured(
            slot,
            cursor,
            || self.map.try_read(),
            |r, pos| Ok(r.capture(pos)),
            |update| match update {
                MapUpdate::All(values) => Ok(self
                    .serialize_all(&values)
                    .map_err(|_| ())?
                    .into_iter()
                    .map(|message| (message.into(), false))
                    .collect()),
                MapUpdate::Changes(changes) => latest(changes)
                    .into_iter()
                    .map(|(key, value)| {
                        let (kind, value) = match value {
                            Some(value) => (MapHeader::Set, value),
                            None => (MapHeader::Remove, Bytes::new()),
                        };
                        let size = (key.len() + value.len()) as u32;
                        let header = ServerHeader::ValueMap(self.id, self.type_id, kind, size);
                        let mut message: FastVec<32> = serialize(&header)?;
                        message.extend_from_slice(&key);
                        message.extend_from_slice(&value);
                        Ok((message.into(), false))
                    })
                    .collect(),
            },
            out,
        )
    }

    fn release(&self, slot: &StateSlot) {
        let map = self.map.try_write();
        let log = map.map(|mut map| map.log.retire(slot.seq()));
        // Freed without the lock.
        drop(log);
    }
}

impl SyncTrait for ValueMap {
    fn sync(&self) -> Result<(), ()> {
        let r = self.map.read();
        self.send_all(self.serialize_all(&r.values).map_err(|_| ())?);
        Ok(())
    }
}
