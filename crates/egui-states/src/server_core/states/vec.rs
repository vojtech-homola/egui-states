use parking_lot::RwLock;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use bytes::Bytes;

use crate::protocol::collections::{VecHeader, serialize_replacement};
use crate::protocol::{FastVec, ServerHeader, check_value_size, serialize};
use crate::server_core::net::sender::MessageSender;
use crate::server_core::passive::{
    Cursor, Item, Kind, Mirror, PassiveSync, StateSlot, Turn, copy_item, take_whole_captured,
};
use crate::server_core::server::SyncTrait;

/// An index into a list. It is resolved against the length of the list under
/// the list's own lock, so the length cannot change between resolving the
/// index and using it.
pub(crate) trait ListIndex: Copy {
    /// The position of an existing item of a list of `len` items, `None`
    /// when the index is out of range.
    fn item(self, len: usize) -> Option<usize>;

    /// The position of an insert into a list of `len` items, which may be
    /// `len` itself; `None` when the index is out of range.
    fn insert(self, len: usize) -> Option<usize>;
}

impl ListIndex for usize {
    fn item(self, len: usize) -> Option<usize> {
        (self < len).then_some(self)
    }

    fn insert(self, len: usize) -> Option<usize> {
        (self <= len).then_some(self)
    }
}

/// A Python list index, where a negative index counts from the end. An
/// insert past either end is out of range instead of being clamped as
/// `list.insert` does, as for the other operations.
impl ListIndex for isize {
    fn item(self, len: usize) -> Option<usize> {
        from_end(self, len).filter(|&index| index < len)
    }

    fn insert(self, len: usize) -> Option<usize> {
        from_end(self, len).filter(|&index| index <= len)
    }
}

/// The position `index` names in a list of `len` items, not yet checked
/// against the end; `None` when a negative index reaches before the start.
fn from_end(index: isize, len: usize) -> Option<usize> {
    if index < 0 {
        len.checked_sub(index.unsigned_abs())
    } else {
        Some(index.unsigned_abs())
    }
}

pub(crate) struct ValueList {
    // #[cfg_attr(not(feature = "python"), allow(dead_code))]
    pub(crate) name: String,
    id: u64,
    type_id: u32,
    list: RwLock<Vec<Bytes>>,
    /// The bytes of the items together, changed under the list's lock; kept
    /// only when the server admits passive clients.
    size: AtomicUsize,
    sender: MessageSender,
    connected: Arc<AtomicBool>,
    mirror: Mirror,
}

impl ValueList {
    #[cfg(test)]
    pub(crate) fn new(
        name: String,
        id: u64,
        type_id: u32,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Self::mirrored(name, id, type_id, sender, connected, Mirror::default())
    }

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
            list: RwLock::new(Vec::new()),
            size: AtomicUsize::new(0),
            sender,
            connected,
            mirror,
        })
    }

    /// Serializes a whole-list replacement, split into frame-sized messages.
    fn serialize_all(&self, vec: &[Bytes]) -> Result<Vec<FastVec<32>>, &'static str> {
        serialize_replacement(
            vec.iter(),
            |item| item.len(),
            |message, item| message.extend_from_slice(item),
            |part, count, size| {
                ServerHeader::ValueVec(self.id, self.type_id, VecHeader::part(part, count), size)
            },
        )
    }

    fn send_all(&self, messages: Vec<FastVec<32>>) {
        for message in messages {
            self.sender.send(message);
        }
    }

    /// The encoded size of the list after a change of `change` bytes: its
    /// items and a few bytes of framing each. Called under the list's lock.
    fn resized(&self, list: &[Bytes], change: isize) -> usize {
        let size = self
            .size
            .load(Ordering::Relaxed)
            .saturating_add_signed(change);
        self.size.store(size, Ordering::Relaxed);
        size + 8 * list.len()
    }

    /// Builds the message of an item change when the active client is
    /// connected or a passive client is registered. Called under the list's
    /// lock before the change is stored, so a failure stores nothing.
    fn item_message(
        &self,
        build: impl FnOnce() -> Result<FastVec<32>, &'static str>,
    ) -> Result<Item, &'static str> {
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

    /// Sends a stored item change: to the passive clients whose entry of the
    /// list would queue it, as a copy of `item`'s message made once for
    /// them, and to the active client, which keeps a message of its own as
    /// without passive clients. `size` is the list's encoded size, when the
    /// server admits passive clients. Called under the list's lock, so the
    /// order is the list's.
    fn item_changed(&self, item: Item, size: Option<usize>) {
        if let Some(size) = size {
            self.mirror
                .item(|| item.message.as_ref().map(copy_item), size);
        }
        if let Some(message) = item.message.filter(|_| item.connected) {
            self.sender.send(message);
        }
    }

    pub(crate) fn set(&self, list: Vec<Bytes>) -> Result<(), String> {
        // the limit applies to single items, not to the whole list
        for value in list.iter() {
            check_value_size(&self.name, value.len())?;
        }

        let mut w = self.list.write();

        if self.connected.load(Ordering::Acquire) {
            self.send_all(self.serialize_all(&list)?);
        }

        if self.mirror.exists() {
            let size = list.iter().map(Bytes::len).sum();
            self.size.store(size, Ordering::Relaxed);
        }
        *w = list;
        // A whole list is sent as a snapshot.
        self.mirror.full();
        Ok(())
    }

    pub(crate) fn get(&self) -> Vec<Bytes> {
        self.list.read().clone()
    }

    pub(crate) fn set_item_py(&self, idx: impl ListIndex, value: Bytes) -> Result<(), String> {
        check_value_size(&self.name, value.len())?;

        let mut w = self.list.write();
        let Some(idx) = idx.item(w.len()) else {
            return Err("Index out of bounds".to_string());
        };

        let item = self.item_message(|| {
            let header = ServerHeader::ValueVec(
                self.id,
                self.type_id,
                VecHeader::Set(idx as u64),
                value.len() as u32,
            );
            let mut message = serialize(&header).map_err(|_| "Serialization error")?;
            message.extend_from_slice(&value);
            Ok(message)
        })?;

        let change = value.len() as isize - w[idx].len() as isize;
        w[idx] = value;
        let size = self.mirror.exists().then(|| self.resized(&w, change));
        self.item_changed(item, size);
        Ok(())
    }

    pub(crate) fn get_item(&self, idx: impl ListIndex) -> Result<Bytes, &'static str> {
        let r = self.list.read();
        let Some(idx) = idx.item(r.len()) else {
            return Err("Index out of bounds");
        };
        Ok(r[idx].clone())
    }

    pub(crate) fn len(&self) -> usize {
        self.list.read().len()
    }

    pub(crate) fn remove_item(&self, idx: impl ListIndex) -> Result<Bytes, &'static str> {
        let mut w = self.list.write();
        let Some(idx) = idx.item(w.len()) else {
            return Err("Index out of bounds");
        };
        let item = self.item_message(|| {
            let header =
                ServerHeader::ValueVec(self.id, self.type_id, VecHeader::Remove(idx as u64), 0);
            serialize(&header).map_err(|_| "Serialization error")
        })?;
        let value = w.remove(idx);
        let size = self
            .mirror
            .exists()
            .then(|| self.resized(&w, -(value.len() as isize)));
        self.item_changed(item, size);

        Ok(value)
    }

    /// Inserts `value` at `idx`, which may be the length to append.
    pub(crate) fn insert_item(&self, idx: impl ListIndex, value: Bytes) -> Result<(), String> {
        check_value_size(&self.name, value.len())?;

        let mut w = self.list.write();
        let Some(idx) = idx.insert(w.len()) else {
            return Err("Index out of bounds".to_string());
        };
        let item = self.item_message(|| {
            let header = ServerHeader::ValueVec(
                self.id,
                self.type_id,
                VecHeader::Insert(idx as u64),
                value.len() as u32,
            );
            let mut message = serialize(&header).map_err(|_| "Serialization error")?;
            message.extend_from_slice(&value);
            Ok(message)
        })?;
        let change = value.len() as isize;
        w.insert(idx, value);
        let size = self.mirror.exists().then(|| self.resized(&w, change));
        self.item_changed(item, size);
        Ok(())
    }

    pub(crate) fn append_item(&self, value: Bytes) -> Result<(), String> {
        check_value_size(&self.name, value.len())?;

        let mut w = self.list.write();
        let item = self.item_message(|| {
            let header =
                ServerHeader::ValueVec(self.id, self.type_id, VecHeader::Add, value.len() as u32);
            let mut message = serialize(&header).map_err(|_| "Failed to serialize header")?;
            message.extend_from_slice(&value);
            Ok(message)
        })?;
        let change = value.len() as isize;
        w.push(value);
        let size = self.mirror.exists().then(|| self.resized(&w, change));
        self.item_changed(item, size);
        Ok(())
    }
}

/// A whole set is a snapshot; a change of one item is queued, as the
/// active client gets it.
impl PassiveSync for ValueList {
    fn kind(&self) -> Kind {
        Kind::Whole
    }

    fn take(&self, slot: &StateSlot, cursor: &mut Cursor, out: &mut Turn) -> Result<bool, ()> {
        // The items are cloned under the lock, which only counts up their
        // references, and encoded after it.
        take_whole_captured(
            slot,
            cursor,
            || self.list.try_read(),
            |r| Vec::<Bytes>::clone(r),
            |list| {
                let messages = self.serialize_all(&list).map_err(|_| ())?;
                Ok(messages.into_iter().map(|m| (m.into(), false)).collect())
            },
            out,
        )
    }
}

impl SyncTrait for ValueList {
    fn sync(&self) -> Result<(), ()> {
        let r = self.list.read();
        self.send_all(self.serialize_all(&r).map_err(|_| ())?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{TRANSFER_CHUNK_SIZE, deserialize_value};

    /// Returns `(header kind, item count, payload bytes)` per sent message.
    fn sent(
        receiver: &mut crate::server_core::net::sender::MessageReceiver,
    ) -> Vec<(&'static str, u64, usize)> {
        let mut messages = Vec::new();
        while let Ok(Some((message, _))) = receiver.try_recv() {
            let message = message.into_bytes();
            let (header, used) = deserialize_value::<ServerHeader>(&message).unwrap();
            let ServerHeader::ValueVec(7, 3, header, size) = header else {
                panic!("not a list message");
            };
            assert_eq!(message.len() - used, size as usize);
            let (kind, count) = match header {
                VecHeader::All(count) => ("all", count),
                VecHeader::Begin(count) => ("begin", count),
                VecHeader::Chunk(count) => ("chunk", count),
                VecHeader::End(count) => ("end", count),
                _ => panic!("not a replacement"),
            };
            messages.push((kind, count, message.len()));
        }
        messages
    }

    #[test]
    fn unsigned_indices_stay_within_the_list() {
        for (index, len, item, insert) in [
            (0usize, 0, None, Some(0)),
            (0, 3, Some(0), Some(0)),
            (2, 3, Some(2), Some(2)),
            (3, 3, None, Some(3)),
            (4, 3, None, None),
            (usize::MAX, 3, None, None),
        ] {
            assert_eq!(index.item(len), item, "item {index} of {len}");
            assert_eq!(index.insert(len), insert, "insert {index} of {len}");
        }
    }

    #[test]
    fn signed_indices_resolve_like_python_lists() {
        for (index, len, item, insert) in [
            (0isize, 0, None, Some(0)),
            (1, 0, None, None),
            (-1, 0, None, None),
            (0, 3, Some(0), Some(0)),
            (2, 3, Some(2), Some(2)),
            (3, 3, None, Some(3)),
            (4, 3, None, None),
            (-1, 3, Some(2), Some(2)),
            (-3, 3, Some(0), Some(0)),
            (-4, 3, None, None),
            (isize::MIN, 3, None, None),
            (isize::MAX, 3, None, None),
        ] {
            assert_eq!(index.item(len), item, "item {index} of {len}");
            assert_eq!(index.insert(len), insert, "insert {index} of {len}");
        }
    }

    /// A negative index is resolved against the length the list has when the
    /// operation runs, and the client is sent the resolved position.
    #[test]
    fn a_signed_index_counts_from_the_current_end() {
        let (sender, mut receiver) = MessageSender::new();
        let list = ValueList::new(
            "root.list".into(),
            7,
            3,
            sender,
            Arc::new(AtomicBool::new(true)),
        );
        let item = |byte: u8| Bytes::from(vec![byte]);
        list.set(vec![item(1), item(2), item(3)]).unwrap();
        let _ = sent(&mut receiver);

        assert_eq!(list.get_item(-1isize).unwrap(), item(3));
        list.set_item_py(-1isize, item(4)).unwrap();
        list.insert_item(-1isize, item(5)).unwrap();
        assert_eq!(list.get(), [item(1), item(2), item(5), item(4)]);
        assert_eq!(list.remove_item(-4isize).unwrap(), item(1));
        assert_eq!(list.get(), [item(2), item(5), item(4)]);

        let mut positions = Vec::new();
        while let Ok(Some((message, _))) = receiver.try_recv() {
            let message = message.into_bytes();
            let (header, _) = deserialize_value::<ServerHeader>(&message).unwrap();
            let ServerHeader::ValueVec(7, 3, header, _) = header else {
                panic!("not a list message");
            };
            positions.push(match header {
                VecHeader::Set(index) => ("set", index),
                VecHeader::Insert(index) => ("insert", index),
                VecHeader::Remove(index) => ("remove", index),
                _ => panic!("not an item message"),
            });
        }
        assert_eq!(positions, [("set", 2), ("insert", 2), ("remove", 0)]);

        for index in [-4isize, 3] {
            assert!(list.get_item(index).is_err());
            assert!(list.set_item_py(index, item(9)).is_err());
            assert!(list.remove_item(index).is_err());
        }
        for index in [-4isize, 4] {
            assert!(list.insert_item(index, item(9)).is_err());
        }
        assert_eq!(list.get(), [item(2), item(5), item(4)]);
    }

    #[test]
    fn insert_sends_only_the_new_item() {
        let (sender, mut receiver) = MessageSender::new();
        let list = ValueList::new(
            "root.list".into(),
            7,
            3,
            sender,
            Arc::new(AtomicBool::new(true)),
        );
        let item = |byte: u8| Bytes::from(vec![byte]);
        list.set(vec![item(1), item(3)]).unwrap();
        let _ = sent(&mut receiver);

        list.insert_item(1usize, item(2)).unwrap();
        list.insert_item(3usize, item(4)).unwrap();
        assert!(list.insert_item(5usize, item(9)).is_err());
        assert_eq!(list.get(), [item(1), item(2), item(3), item(4)]);

        let mut inserts = Vec::new();
        while let Ok(Some((message, _))) = receiver.try_recv() {
            let message = message.into_bytes();
            let (header, used) = deserialize_value::<ServerHeader>(&message).unwrap();
            let ServerHeader::ValueVec(7, 3, VecHeader::Insert(index), 1) = header else {
                panic!("not an insert of one byte");
            };
            inserts.push((index, message[used]));
        }
        assert_eq!(inserts, [(1, 2), (3, 4)]);
    }

    #[test]
    fn a_large_replacement_is_split_into_chunks() {
        let (sender, mut receiver) = MessageSender::new();
        let list = ValueList::new(
            "root.list".into(),
            7,
            3,
            sender,
            Arc::new(AtomicBool::new(true)),
        );
        let kinds = |messages: &[(&'static str, u64, usize)]| {
            messages
                .iter()
                .map(|(kind, count, _)| (*kind, *count))
                .collect::<Vec<_>>()
        };

        list.set(vec![Bytes::from(vec![1u8; 4]); 2]).unwrap();
        assert_eq!(kinds(&sent(&mut receiver)), [("all", 2)]);

        list.set(vec![Bytes::from(vec![0u8; TRANSFER_CHUNK_SIZE / 10]); 25])
            .unwrap();
        let messages = sent(&mut receiver);
        assert_eq!(kinds(&messages), [("begin", 10), ("chunk", 10), ("end", 5)]);
        // Headers are a few bytes on top of the chunk size.
        assert!(
            messages
                .iter()
                .all(|(.., len)| *len < TRANSFER_CHUNK_SIZE + 64)
        );
    }
}
