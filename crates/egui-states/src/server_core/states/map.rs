use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;

use crate::protocol::collections::{MapHeader, serialize_replacement};
use crate::protocol::{FastVec, ServerHeader, check_value_size, serialize};
use crate::server_core::net::sender::MessageSender;
use crate::server_core::passive::{EntryCell, Kind, Mirror, PassiveSync, take_whole};
use crate::server_core::server::SyncTrait;

pub(crate) struct ValueMap {
    // #[cfg_attr(not(feature = "python"), allow(dead_code))]
    pub(crate) name: String,
    id: u64,
    type_id: u32,
    map: RwLock<HashMap<Bytes, Bytes>>,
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

        *w = map;
        self.mirror.full();
        Ok(())
    }

    pub(crate) fn get(&self) -> HashMap<Bytes, Bytes> {
        self.map.read().clone()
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

        match w.get_mut(&key) {
            Some(v) => *v = value,
            None => {
                w.insert(key, value);
            }
        }
        self.mirror.full();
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
        self.mirror.full();

        if self.connected.load(Ordering::Acquire) {
            let header =
                ServerHeader::ValueMap(self.id, self.type_id, MapHeader::Remove, key.len() as u32);
            let mut data = serialize(&header)?;
            data.extend_from_slice(key);
            self.sender.send(data);
        }

        drop(w);
        Ok(Some(old))
    }

    pub(crate) fn len(&self) -> usize {
        self.map.read().len()
    }
}

/// Tracked as a whole: any change resends the whole collection.
impl PassiveSync for ValueMap {
    fn kind(&self) -> Kind {
        Kind::Whole
    }

    fn take(&self, entry: &EntryCell, out: &mut Vec<(Bytes, bool)>) -> Result<bool, ()> {
        take_whole(
            entry,
            || self.map.read(),
            |r| {
                let messages = self.serialize_all(r).map_err(|_| ())?;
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
