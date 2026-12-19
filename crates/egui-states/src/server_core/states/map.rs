use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;

use crate::protocol::collections::{MapHeader, serialize_replacement};
use crate::protocol::{FastVec, ServerHeader, check_value_size, serialize};
use crate::server_core::net::sender::MessageSender;
use crate::server_core::passive::{
    Capture, Cursor, Kind, Mirror, PassiveSync, Position, StateSlot, Turn, take_whole_captured,
};
use crate::server_core::server::SyncTrait;

#[derive(Default)]
struct Map {
    values: HashMap<Bytes, Bytes>,
    bytes: usize,
    base: u64,
    // At most one version per live key. Removing keys starts a fresh base.
    versions: HashMap<Bytes, u64>,
}

enum MapChange {
    All(HashMap<Bytes, Bytes>),
    Items(Vec<(Bytes, Bytes)>),
}

impl Map {
    fn large(&self) -> bool {
        self.values.len() > 256 || self.bytes > 8192
    }

    fn capture(&self, pos: Position) -> Capture<MapChange> {
        if pos.seq != 0 && pos.seq >= self.base && self.large() {
            let mut cost = 0;
            let mut items = Vec::new();
            for (key, &seq) in &self.versions {
                if seq > pos.seq {
                    let value = &self.values[key];
                    cost += 16 + key.len() + value.len();
                    if cost >= self.bytes {
                        break;
                    }
                    items.push((key.clone(), value.clone()));
                }
            }
            if cost < self.bytes {
                return Capture {
                    full: false,
                    front: 0,
                    end: 0,
                    content: MapChange::Items(items),
                };
            }
        }
        Capture::snapshot(MapChange::All(self.values.clone()))
    }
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
            w.versions = HashMap::new();
            w.base = self.mirror.changed();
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
            let seq = self.mirror.changed();
            let large = w.large();
            let (klen, vlen) = (key.len(), value.len());
            let old = w.values.insert(key.clone(), value);
            w.bytes += klen + vlen;
            if let Some(old) = old {
                w.bytes -= klen + old.len();
            }
            if large != w.large() {
                w.versions = HashMap::new();
                w.base = seq;
            } else if large {
                w.versions.insert(key, seq);
            }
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
            w.base = self.mirror.changed();
            w.versions.clear();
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
            |change| {
                let mut messages = Vec::new();
                match change {
                    MapChange::All(values) => {
                        for message in self.serialize_all(&values).map_err(|_| ())? {
                            messages.push((message.into(), false));
                        }
                    }
                    MapChange::Items(items) => {
                        for (key, value) in items {
                            let header = ServerHeader::ValueMap(
                                self.id,
                                self.type_id,
                                MapHeader::Set,
                                (key.len() + value.len()) as u32,
                            );
                            let mut message = serialize::<_, 32>(&header)?;
                            message.extend_from_slice(&key);
                            message.extend_from_slice(&value);
                            messages.push((message.into(), false));
                        }
                    }
                }
                Ok(messages)
            },
            out,
        )
    }
}

impl SyncTrait for ValueMap {
    fn sync(&self) -> Result<(), ()> {
        let r = self.map.read();
        self.send_all(self.serialize_all(&r.values).map_err(|_| ())?);
        Ok(())
    }
}
