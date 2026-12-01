//! Marking and taking of passive entries, without sockets: a test hub
//! registers connections and takes their entries as their threads would.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures_util::FutureExt;

use super::*;
use crate::protocol::ServerHeader;
use crate::protocol::data::{DataType, MultiDataHeader};
use crate::protocol::image::{ImageMultiHeader, ImageType};
use crate::server_core::net::sender::MessageSender;
use crate::server_core::signals::SignalsManager;
use crate::server_core::states::data::{Data, DataMulti, u16_slice};
use crate::server_core::states::data_take::{DataMultiTake, DataTake};
use crate::server_core::states::image::common::ImageData;
use crate::server_core::states::image::multi::ImageMulti;
use crate::server_core::states::image::single::Image;
use crate::server_core::states::map::ValueMap;
use crate::server_core::states::value::{ValueCore, ValueStaticCore, ValueTakeCore};
use crate::server_core::states::vec::ValueList;

type Frames = Vec<(Bytes, bool)>;

/// The client of a test connection.
fn viewer() -> ClientInfo {
    ClientInfo::new(
        1,
        "127.0.0.1:1".into(),
        crate::protocol::Role::Passive,
        String::new(),
    )
}

/// A change of the state at the index, made with a byte.
type Change<'a> = (usize, Box<dyn Fn(u8) + 'a>);

/// The states of a test server: all registered with one hub, and no active
/// client.
struct States {
    hub: Arc<Hub>,
    value: Arc<ValueCore>,
    statics: Arc<ValueStaticCore>,
    take: Arc<ValueTakeCore>,
    list: Arc<ValueList>,
    map: Arc<ValueMap>,
    image: Arc<Image>,
    images: Arc<ImageMulti>,
    data: Arc<Data>,
    multi: Arc<DataMulti>,
    data_take: Arc<DataTake>,
    multi_take: Arc<DataMultiTake>,
}

const VALUE: usize = 0;
const STATIC: usize = 1;
const TAKE: usize = 2;
const LIST: usize = 3;
const MAP: usize = 4;
const IMAGE: usize = 5;
const IMAGES: usize = 6;
const DATA: usize = 7;
const MULTI: usize = 8;
const DATA_TAKE: usize = 9;
const MULTI_TAKE: usize = 10;

impl States {
    fn new() -> Self {
        Self::with_hub(Some(Hub::new()))
    }

    fn with_hub(hub: Option<Arc<Hub>>) -> Self {
        let (sender, _receiver) = MessageSender::new();
        let connected = Arc::new(AtomicBool::new(false));
        let mirror = |index: usize| Mirror::new(index as u32, hub.clone());
        let s = || sender.clone();
        let c = || connected.clone();
        let value = ValueCore::mirrored(
            "root.value".into(),
            10,
            1,
            Bytes::from_static(&[0]),
            s(),
            c(),
            SignalsManager::new(),
            mirror(VALUE),
        );
        let statics = ValueStaticCore::mirrored(
            "root.static".into(),
            11,
            1,
            Bytes::from_static(&[0]),
            s(),
            c(),
            mirror(STATIC),
        );
        let take = ValueTakeCore::mirrored("root.take".into(), 12, 1, s(), c(), mirror(TAKE));
        let list = ValueList::mirrored("root.list".into(), 13, 1, s(), c(), mirror(LIST));
        let map = ValueMap::mirrored("root.map".into(), 14, 1, s(), c(), mirror(MAP));
        let image = Image::mirrored("root.image".into(), 15, None, s(), c(), mirror(IMAGE));
        let images = ImageMulti::mirrored("root.images".into(), 16, None, s(), c(), mirror(IMAGES));
        let data = Data::mirrored(
            "root.data".into(),
            17,
            DataType::U16,
            None,
            s(),
            c(),
            mirror(DATA),
        );
        let multi = DataMulti::mirrored(
            "root.multi".into(),
            18,
            DataType::U16,
            None,
            s(),
            c(),
            mirror(MULTI),
        );
        let data_take = DataTake::mirrored(
            "root.data_take".into(),
            19,
            DataType::U8,
            None,
            s(),
            c(),
            mirror(DATA_TAKE),
        );
        let multi_take = DataMultiTake::mirrored(
            "root.multi_take".into(),
            20,
            DataType::U8,
            None,
            s(),
            c(),
            mirror(MULTI_TAKE),
        );
        let hub = hub.unwrap_or_default();
        hub.install(&[
            (value.clone() as Arc<dyn PassiveSync>, Class::Small),
            (statics.clone(), Class::Small),
            (take.clone(), Class::Small),
            (list.clone(), Class::Small),
            (map.clone(), Class::Small),
            (image.clone(), Class::Bulk),
            (images.clone(), Class::Bulk),
            (data.clone(), Class::Bulk),
            (multi.clone(), Class::Bulk),
            (data_take.clone(), Class::Bulk),
            (multi_take.clone(), Class::Bulk),
        ]);
        Self {
            hub,
            value,
            statics,
            take,
            list,
            map,
            image,
            images,
            data,
            multi,
            data_take,
            multi_take,
        }
    }

    fn state(&self, index: usize) -> Arc<dyn PassiveSync> {
        self.hub.states()[index].state().unwrap()
    }

    /// One unit of `index` for `conn`, and whether more is owed.
    fn take(&self, conn: &PassiveConn, index: usize) -> (Frames, bool) {
        let mut out = Turn::default();
        let more = self.state(index).take(conn.entry(index), &mut out).unwrap();
        (out.messages, more)
    }

    /// Every unit `conn` is owed of `index`, one per call.
    fn drain(&self, conn: &PassiveConn, index: usize) -> Vec<Frames> {
        let mut units = Vec::new();
        loop {
            let (out, more) = self.take(conn, index);
            if !out.is_empty() {
                units.push(out);
            }
            if !more {
                return units;
            }
        }
    }

    /// Takes everything `conn` is owed and clears its dirty bits, as its
    /// thread does once it has caught up.
    fn catch_up(&self, conn: &PassiveConn) {
        for index in 0..conn.len() {
            conn.clear_dirty(index);
            self.drain(conn, index);
        }
        while conn.woken().now_or_never().is_some() {}
    }
}

fn image(value: u8) -> ImageData<'static> {
    let pixels: &'static [u8] = Box::leak(vec![value; 4].into_boxed_slice());
    ImageData::packed(pixels, [2, 2], ImageType::Gray)
}

/// The bytes of every message of `units`.
fn bytes(units: &[Frames]) -> Vec<Vec<u8>> {
    units
        .iter()
        .flatten()
        .map(|(message, _)| message.to_vec())
        .collect()
}

/// The header of a message.
fn header(message: &[u8]) -> ServerHeader {
    postcard::take_from_bytes::<ServerHeader>(message)
        .unwrap()
        .0
}

/// A change gives the entry work and sets the dirty bit and wakes the
/// thread once; a second change before the thread took the entry does not
/// wake it again. Taking the entry clears it and ends on the newest
/// content, as a newly joined connection gets it; a later change gives it
/// work again. The same for every state kind.
#[test]
fn a_change_flags_the_entry_and_wakes_once() {
    let states = States::new();
    let conn = states.hub.join(viewer());
    let changes: [Change<'_>; 10] = [
        (
            VALUE,
            Box::new(|v| states.value.set(Bytes::from(vec![v]), false).unwrap()),
        ),
        (
            STATIC,
            Box::new(|v| states.statics.set(Bytes::from(vec![v])).unwrap()),
        ),
        (
            LIST,
            Box::new(|v| states.list.append_item(Bytes::from(vec![v])).unwrap()),
        ),
        (
            MAP,
            Box::new(|v| {
                states
                    .map
                    .set_item(Bytes::from(vec![v]), Bytes::from(vec![v]))
                    .unwrap()
            }),
        ),
        (
            IMAGE,
            Box::new(|v| states.image.set_image(image(v), None, false).unwrap()),
        ),
        (
            IMAGES,
            Box::new(|v| states.images.set_image(1, image(v), None, false).unwrap()),
        ),
        (
            DATA,
            Box::new(|v| states.data.set(u16_slice(&[v.into()]), false).unwrap()),
        ),
        (
            MULTI,
            Box::new(|v| states.multi.set(2, u16_slice(&[v.into()]), false).unwrap()),
        ),
        (
            DATA_TAKE,
            Box::new(|v| {
                let slice = [v];
                let data = crate::server_core::states::data::DataSlice {
                    bytes: &slice,
                    data_type: DataType::U8,
                    header: None,
                };
                states.data_take.set(data, false, true, false).unwrap()
            }),
        ),
        (
            MULTI_TAKE,
            Box::new(|v| {
                let slice = [v];
                let data = crate::server_core::states::data::DataSlice {
                    bytes: &slice,
                    data_type: DataType::U8,
                    header: None,
                };
                states.multi_take.set(3, data, false, true, false).unwrap()
            }),
        ),
    ];
    // A new connection is owed everything.
    for index in 0..conn.len() {
        assert!(conn.is_dirty(index));
        assert!(conn.entry(index).lock().has_work());
    }
    states.catch_up(&conn);

    for (index, change) in &changes {
        let index = *index;
        change(1);
        assert!(conn.is_dirty(index), "state {index}");
        assert!(conn.entry(index).lock().has_work(), "state {index}");
        assert!(conn.woken().now_or_never().is_some(), "state {index}");
        change(2);
        assert!(conn.woken().now_or_never().is_none(), "state {index}");

        assert!(conn.clear_dirty(index));
        let mut units = states.drain(&conn, index);
        assert!(!conn.entry(index).lock().has_work(), "state {index}");
        let fresh = states.hub.join(viewer());
        let mut expected = states.drain(&fresh, index);
        if index == IMAGES || index == MULTI || index == MULTI_TAKE {
            // Only the changed key is owed, not the reset before it.
            expected.remove(0);
        }
        if index == DATA_TAKE || index == MULTI_TAKE {
            // Both takes are delivered, the second is the cached one.
            assert_eq!(units.len(), 2, "state {index}");
            units.remove(0);
        }
        if index == LIST || index == MAP {
            // Both item changes are delivered, not the whole collection.
            assert_eq!(units.iter().flatten().count(), 2, "state {index}");
        } else {
            assert_eq!(bytes(&units), bytes(&expected), "state {index}");
        }
        states.hub.leave(&fresh);

        change(3);
        assert!(conn.is_dirty(index), "state {index}");
        assert!(conn.woken().now_or_never().is_some(), "state {index}");
        states.catch_up(&conn);
    }
}

/// A value take keeps nothing: a new round is empty and clears the entry;
/// later takes are queued and all sent in one turn.
#[test]
fn a_value_take_round_is_empty_and_its_takes_are_queued() {
    let states = States::new();
    let conn = states.hub.join(viewer());
    let (out, more) = states.take(&conn, TAKE);
    assert!(out.is_empty() && !more);
    assert!(!conn.entry(TAKE).lock().has_work());
    states.take.set(Bytes::from_static(&[1]), false).unwrap();
    states.take.set(Bytes::from_static(&[2]), true).unwrap();
    assert!(!conn.entry(TAKE).lock().is_full());
    let (out, more) = states.take(&conn, TAKE);
    assert_eq!(out.len(), 2);
    assert!(!more);
}

/// Uncached and cached takes and removals reach a passive client through
/// the queue, without a new round.
#[test]
fn takes_and_removals_are_queued_without_a_new_round() {
    let states = States::new();
    let conn = states.hub.join(viewer());
    states.catch_up(&conn);
    let slice = [7];
    let data = || crate::server_core::states::data::DataSlice {
        bytes: &slice,
        data_type: DataType::U8,
        header: None,
    };
    states.data_take.set(data(), false, false, false).unwrap();
    states
        .multi_take
        .set(1, data(), false, false, false)
        .unwrap();
    states.data_take.set(data(), false, true, false).unwrap();
    states.multi_take.remove_index(1).unwrap();
    for index in [DATA_TAKE, MULTI_TAKE] {
        let entry = conn.entry(index).lock();
        assert!(!entry.is_full(), "state {index}");
        assert_eq!(entry.queued(), 2, "state {index}");
    }
}

/// A client write that "the server wins" drops is not stored, so it does
/// not flag; one that is stored does.
#[test]
fn a_dropped_client_write_does_not_flag() {
    use crate::server_core::server::Acknowledge;

    let (sender, _receiver) = MessageSender::new();
    let connected = Arc::new(AtomicBool::new(true));
    let hub = Hub::new();
    let value = ValueCore::mirrored(
        "root.value".into(),
        10,
        1,
        Bytes::from_static(&[0]),
        sender,
        connected,
        SignalsManager::new(),
        Mirror::new(0, Some(hub.clone())),
    );
    hub.install(&[(value.clone(), Class::Small)]);
    let conn = hub.join(viewer());
    value.take(conn.entry(0), &mut Turn::default()).unwrap();
    // The server's set waits for the client's acknowledgement.
    crate::server_core::server::SyncTrait::sync(&*value).unwrap();
    value.acknowledge();
    value.set(Bytes::from_static(&[1]), false).unwrap();
    value.take(conn.entry(0), &mut Turn::default()).unwrap();
    assert!(!conn.entry(0).lock().has_work());

    value
        .update_value(1, false, Bytes::from_static(&[2]))
        .unwrap();
    assert!(!conn.entry(0).lock().has_work(), "a dropped write flagged");
    value.acknowledge();
    value
        .update_value(1, false, Bytes::from_static(&[3]))
        .unwrap();
    assert!(
        conn.entry(0).lock().has_work(),
        "a stored write did not flag"
    );
}

/// A captured snapshot is encoded after the storage lock is released: the
/// producers of the state wait only for the capture.
#[test]
fn a_captured_snapshot_is_encoded_after_the_storage_lock() {
    let storage = parking_lot::RwLock::new(Bytes::from_static(&[1]));
    let cell = EntryCell::new(Kind::Whole);
    let mut out = Turn::default();
    take_whole_captured(
        &cell,
        |wait| storage.try_read_for(wait),
        |value| Bytes::clone(value),
        |value| {
            assert!(storage.try_write().is_some(), "the storage is still locked");
            Ok(vec![(SenderData::Shared(value), false)])
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(out.snapshots, 1);
    assert!(!cell.lock().is_full());
}

/// A change that would leave an entry waiting for a snapshot as it is does
/// not take the entry's lock: a producer never waits for a passive thread
/// that holds it.
#[test]
fn a_mark_on_an_entry_waiting_for_a_snapshot_needs_no_lock() {
    let states = Arc::new(States::new());
    states.data.set(u16_slice(&[]), false).unwrap();
    states.multi.set(1, u16_slice(&[]), false).unwrap();
    let conn = states.hub.join(viewer());
    // A new connection waits for a snapshot of every state.
    let held = [DATA, MULTI, LIST, MAP].map(|index| conn.entry(index).lock());
    let producer = {
        let states = states.clone();
        std::thread::spawn(move || {
            states.data.add(u16_slice(&[1]), false).unwrap();
            states.multi.add(1, u16_slice(&[1]), false).unwrap();
            states.list.append_item(Bytes::from_static(&[1])).unwrap();
            states
                .map
                .set_item(Bytes::from_static(&[1]), Bytes::from_static(&[1]))
                .unwrap();
        })
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while !producer.is_finished() {
        assert!(Instant::now() < deadline, "a producer waited for an entry");
        std::thread::sleep(Duration::from_millis(1));
    }
    producer.join().unwrap();
    drop(held);
    for index in [DATA, MULTI, LIST, MAP] {
        assert!(conn.entry(index).lock().is_full(), "state {index}");
    }
}

/// A change of one key flags only that key; a removed key is sent as its
/// removal.
#[test]
fn keyed_states_flag_only_the_changed_key() {
    let states = States::new();
    let conn = states.hub.join(viewer());
    for key in 0..4 {
        states
            .multi
            .set(key, u16_slice(&[key as u16]), false)
            .unwrap();
        states
            .images
            .set_image(key, image(key as u8), None, false)
            .unwrap();
    }
    states.catch_up(&conn);

    states.multi.add(2, u16_slice(&[9]), false).unwrap();
    states.multi.remove_index(3).unwrap();
    states.images.remove_index(1).unwrap();
    assert_eq!(conn.entry(MULTI).lock().flagged_keys(), [2, 3]);
    assert_eq!(conn.entry(IMAGES).lock().flagged_keys(), [1]);

    let units = states.drain(&conn, MULTI);
    assert_eq!(units.len(), 2);
    assert!(matches!(
        header(&units[0][0].0),
        ServerHeader::MultiData(18, MultiDataHeader::Modify(2, _))
    ));
    assert!(matches!(
        header(&units[1][0].0),
        ServerHeader::MultiData(18, MultiDataHeader::Remove(3))
    ));
    let units = states.drain(&conn, IMAGES);
    assert!(matches!(
        header(&units[0][0].0),
        ServerHeader::ImageMulti(16, ImageMultiHeader::Remove(1))
    ));
}

/// The keys of a state with keyed parts of a message.
fn key_of(message: &[u8]) -> Option<u32> {
    match header(message) {
        ServerHeader::MultiData(
            _,
            MultiDataHeader::Modify(key, _) | MultiDataHeader::Remove(key),
        ) => Some(key),
        ServerHeader::ImageMulti(
            _,
            ImageMultiHeader::Modify(key, ..) | ImageMultiHeader::Remove(key),
        ) => Some(key),
        _ => None,
    }
}

/// A keyed entry that asks for everything yields the reset alone, then one
/// key per call, in the order of the active synchronization. A key removed
/// before its turn is sent as its removal, a key added after the reset once,
/// and a reset in between starts over with a reset.
#[test]
fn a_keyed_snapshot_is_a_reset_then_one_key_per_call() {
    let states = States::new();
    for key in [5, 1, 3] {
        states
            .images
            .set_image(key, image(key as u8), None, false)
            .unwrap();
    }
    let conn = states.hub.join(viewer());
    let (reset, more) = states.take(&conn, IMAGES);
    assert!(more);
    assert_eq!(reset.len(), 1);
    assert!(matches!(
        header(&reset[0].0),
        ServerHeader::ImageMulti(16, ImageMultiHeader::Reset)
    ));
    // The image collection's synchronization sends its keys ascending.
    assert_eq!(conn.entry(IMAGES).lock().flagged_keys(), [1, 3, 5]);

    states.images.remove_index(3).unwrap();
    states.images.set_image(9, image(9), None, false).unwrap();
    let keys = states
        .drain(&conn, IMAGES)
        .iter()
        .map(|unit| {
            let (message, _) = &unit[0];
            let removed = matches!(
                header(message),
                ServerHeader::ImageMulti(_, ImageMultiHeader::Remove(_))
            );
            (key_of(message).unwrap(), removed)
        })
        .collect::<Vec<_>>();
    assert_eq!(keys, [(1, false), (3, true), (5, false), (9, false)]);

    // A reset between two keys starts over.
    states.images.reset_images().unwrap();
    states.images.set_image(2, image(2), None, false).unwrap();
    states.images.set_image(4, image(4), None, false).unwrap();
    let (first, _) = states.take(&conn, IMAGES);
    assert!(matches!(
        header(&first[0].0),
        ServerHeader::ImageMulti(16, ImageMultiHeader::Reset)
    ));
    states.images.reset_images().unwrap();
    states.images.set_image(7, image(7), None, false).unwrap();
    let units = states.drain(&conn, IMAGES);
    assert!(matches!(
        header(&units[0][0].0),
        ServerHeader::ImageMulti(16, ImageMultiHeader::Reset)
    ));
    assert_eq!(
        units[1..]
            .iter()
            .map(|unit| key_of(&unit[0].0).unwrap())
            .collect::<Vec<_>>(),
        [7]
    );

    // A data collection's synchronization sends its keys in the storage's
    // order, and so does its snapshot.
    for key in [8, 2, 6] {
        states.multi.set(key, u16_slice(&[1]), false).unwrap();
    }
    let fresh = states.hub.join(viewer());
    let order = states
        .drain(&fresh, MULTI)
        .iter()
        .skip(1)
        .map(|unit| key_of(&unit[0].0).unwrap())
        .collect::<Vec<_>>();
    let mut sync_order = Vec::new();
    {
        let (sender, mut receiver) = MessageSender::new();
        let synced = DataMulti::new(
            "root.multi".into(),
            18,
            DataType::U16,
            None,
            sender,
            Arc::new(AtomicBool::new(true)),
        );
        for key in [8, 2, 6] {
            synced.set(key, u16_slice(&[1]), false).unwrap();
        }
        crate::server_core::server::SyncTrait::sync(&*synced).unwrap();
        for (message, _) in receiver.drain() {
            if let Some(key) = key_of(&message) {
                sync_order.push(key);
            }
        }
    }
    assert_eq!(order, sync_order);
}

/// A sliding window of keys does not leave a slow passive a key to resend
/// for every key ever set: the entry stays within twice the keys of the
/// state plus the slack, and catches up with one reset and the present
/// keys.
#[test]
fn key_churn_is_bounded_and_ends_equal_to_the_server() {
    let states = States::new();
    let conn = states.hub.join(viewer());
    states.catch_up(&conn);
    // The state holds 11 keys between a set and the removal after it.
    let bound = 2 * 11 + KEY_SLACK;
    for k in 0..100_000u32 {
        states.multi.set(k, u16_slice(&[1]), false).unwrap();
        states.images.set_image(k, image(1), None, false).unwrap();
        if k >= 10 {
            states.multi.remove_index(k - 10).unwrap();
            states.images.remove_index(k - 10).unwrap();
        }
        for index in [MULTI, IMAGES] {
            assert!(conn.entry(index).lock().flagged_keys().len() <= bound);
        }
    }
    for index in [MULTI, IMAGES] {
        let units = states.drain(&conn, index);
        assert!(units.len() <= 1 + bound, "{} units", units.len());
        let fresh = states.hub.join(viewer());
        let mut applied = HashMap::new();
        let mut expected = HashMap::new();
        apply_keyed(&mut applied, &units);
        apply_keyed(&mut expected, &states.drain(&fresh, index));
        states.hub.leave(&fresh);
        assert_eq!(applied, expected);
        assert_eq!(expected.len(), 10);
    }
}

/// Applies the messages of a keyed state as a client does: a reset drops
/// every key, a removal one key, and a set replaces the key's content.
fn apply_keyed(model: &mut HashMap<u32, Vec<u8>>, units: &[Frames]) {
    for (message, _) in units.iter().flatten() {
        match header(message) {
            ServerHeader::MultiData(_, MultiDataHeader::Reset)
            | ServerHeader::ImageMulti(_, ImageMultiHeader::Reset)
            | ServerHeader::DataMultiTake(_, crate::protocol::data::DataMultiTakeHeader::Reset) => {
                model.clear()
            }
            ServerHeader::MultiData(_, MultiDataHeader::Remove(key))
            | ServerHeader::ImageMulti(_, ImageMultiHeader::Remove(key)) => {
                model.remove(&key);
            }
            ServerHeader::MultiData(_, MultiDataHeader::Modify(key, _))
            | ServerHeader::ImageMulti(_, ImageMultiHeader::Modify(key, ..)) => {
                model.insert(key, message.to_vec());
            }
            other => panic!("not a keyed message: {:?}", std::mem::discriminant(&other)),
        }
    }
}

/// Debug builds catch a storage lock taken while an entry mutex is held.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "entry mutex is held")]
fn a_storage_lock_under_an_entry_lock_is_caught() {
    let states = States::new();
    let conn = states.hub.join(viewer());
    let _held = conn.entry(VALUE).lock();
    let _ = states
        .state(DATA)
        .take(conn.entry(DATA), &mut Turn::default());
}

/// A deterministic xorshift generator.
struct Random(u64);

impl Random {
    fn next(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

/// What a passive client holds after it applied the messages of a state.
#[derive(Debug, Default, PartialEq)]
enum Applied {
    #[default]
    Nothing,
    Whole(Vec<Vec<u8>>),
    Keyed(HashMap<u32, Vec<u8>>),
    Data(Vec<u8>),
}

/// Applies the elements of a small `Data` message as a client does: a set
/// replaces them, an add appends to them, a reset drops them.
pub(super) fn apply_data(data: &mut Vec<u8>, message: &[u8]) {
    use crate::protocol::data::{DataHeader, HeaderUpdate, TransportType};
    let (header, rest) = postcard::take_from_bytes::<ServerHeader>(message).unwrap();
    let (transport, len, update) = match header {
        ServerHeader::Data(_, DataHeader::All(_, transport, len, update)) => {
            (transport, len, update)
        }
        // The data is not set yet.
        ServerHeader::Data(_, DataHeader::Reset) => {
            data.clear();
            return;
        }
        _ => panic!("not a whole data message"),
    };
    let skip = match update {
        HeaderUpdate::Set(header) => header.size as usize,
        HeaderUpdate::Keep => 0,
    };
    let elements = &rest[skip..skip + len as usize];
    match transport {
        TransportType::Set(_) => *data = elements.to_vec(),
        TransportType::Add(_) => data.extend_from_slice(elements),
        _ => panic!("unexpected data transport"),
    }
}

/// Applies one unit of `index` to `applied`.
fn apply(applied: &mut Applied, index: usize, unit: &Frames) {
    if index == DATA {
        if !matches!(applied, Applied::Data(_)) {
            *applied = Applied::Data(Vec::new());
        }
        let Applied::Data(data) = applied else {
            unreachable!()
        };
        for (message, _) in unit {
            apply_data(data, message);
        }
    } else if index == IMAGES || index == MULTI {
        if !matches!(applied, Applied::Keyed(_)) {
            *applied = Applied::Keyed(HashMap::new());
        }
        let Applied::Keyed(model) = applied else {
            unreachable!()
        };
        apply_keyed(model, std::slice::from_ref(unit));
    } else {
        *applied = Applied::Whole(unit.iter().map(|(message, _)| message.to_vec()).collect());
    }
}

/// Producers change Data, Image, ImageMulti and Value from eight threads
/// while passive connections join, take what they are owed and leave in a
/// loop. Nothing deadlocks, and every connection that stays ends with what
/// the server holds.
#[test]
fn producers_and_passives_never_deadlock_and_passives_converge() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        stress();
        let _ = done.send(());
    });
    match finished.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("the stress test stalled for 10 s: a deadlock")
        }
        Err(error) => panic!("the stress test failed: {error}"),
    }
}

fn stress() {
    let states = Arc::new(States::new());
    let running = Arc::new(AtomicBool::new(true));
    let mut producers = Vec::new();
    for thread in 0..8u64 {
        let (states, running) = (states.clone(), running.clone());
        producers.push(std::thread::spawn(move || {
            let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ (thread + 1));
            while running.load(Ordering::Acquire) {
                let v = random.next(250) as u8;
                match thread % 4 {
                    0 => {
                        let _ = states.data.set(u16_slice(&[v.into(), 1]), false);
                        let _ = states.data.add(u16_slice(&[v.into()]), false);
                    }
                    1 => {
                        let _ = states.image.set_image(image(v), None, false);
                        let _ =
                            states
                                .image
                                .update_image(&[1, 1], image(v), None, false, None, false);
                    }
                    2 => {
                        let key = random.next(6) as u32;
                        match random.next(4) {
                            0 => {
                                let _ = states.images.remove_index(key);
                            }
                            1 if key == 0 => {
                                let _ = states.images.reset_images();
                            }
                            _ => {
                                let _ = states.images.set_image(key, image(v), None, false);
                            }
                        }
                    }
                    _ => {
                        let _ = states.value.set(Bytes::from(vec![v]), false);
                    }
                }
            }
        }));
    }

    let indices = [VALUE, IMAGE, IMAGES, DATA];
    let mut passives = Vec::new();
    for thread in 0..3u64 {
        let (states, running) = (states.clone(), running.clone());
        passives.push(std::thread::spawn(move || {
            let mut random = Random(0x1234_5678 ^ (thread + 1));
            let mut kept = None;
            while running.load(Ordering::Acquire) {
                let conn = states.hub.join(viewer());
                let mut applied: [Applied; 4] = Default::default();
                let turns = random.next(50) + 1;
                for _ in 0..turns {
                    for (slot, &index) in indices.iter().enumerate() {
                        if conn.clear_dirty(index) {
                            let (out, more) = states.take(&conn, index);
                            if !out.is_empty() {
                                apply(&mut applied[slot], index, &out);
                            }
                            if more {
                                conn.set_dirty(index);
                            }
                        }
                    }
                }
                if random.next(3) == 0 || !running.load(Ordering::Acquire) {
                    kept = Some((conn, applied));
                    break;
                }
                states.hub.leave(&conn);
            }
            kept
        }));
    }

    std::thread::sleep(Duration::from_secs(2));
    running.store(false, Ordering::Release);
    for producer in producers {
        producer.join().unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    for passive in passives {
        let Some((conn, mut applied)) = passive.join().unwrap() else {
            continue;
        };
        // The connection takes what it is still owed, as its thread would.
        for (slot, &index) in indices.iter().enumerate() {
            while conn.clear_dirty(index) {
                assert!(Instant::now() < deadline, "the passive did not catch up");
                let (out, more) = states.take(&conn, index);
                if !out.is_empty() {
                    apply(&mut applied[slot], index, &out);
                }
                if more {
                    conn.set_dirty(index);
                }
            }
        }
        let fresh = states.hub.join(viewer());
        for (slot, &index) in indices.iter().enumerate() {
            let mut expected = Applied::Nothing;
            for unit in states.drain(&fresh, index) {
                apply(&mut expected, index, &unit);
            }
            assert_eq!(applied[slot], expected, "state {index}");
        }
        states.hub.leave(&fresh);
        states.hub.leave(&conn);
    }
}

/// Every snapshot is built with the entry released, the new round of a
/// take state too: the entry mutex is a leaf every producer touches.
#[cfg(debug_assertions)]
#[test]
fn snapshots_are_built_without_the_entry_lock() {
    let cell = EntryCell::new(Kind::Takes);
    let mut out = Turn::default();
    let more = take_takes(
        &cell,
        |_| Some(()),
        |_| {
            assert_no_entry_lock();
            Ok((Vec::new(), vec![1]))
        },
        |_, _| {
            assert_no_entry_lock();
            Ok(Vec::new())
        },
        false,
        &mut out,
    )
    .unwrap();
    assert!(more, "the cached key is owed after the round");
    take_takes(
        &cell,
        |_| Some(()),
        |_| unreachable!("a second round"),
        |_, _| {
            assert_no_entry_lock();
            Ok(Vec::new())
        },
        false,
        &mut out,
    )
    .unwrap();

    let cell = EntryCell::new(Kind::Whole);
    take_whole(
        &cell,
        |_| Some(()),
        |_| {
            assert_no_entry_lock();
            Ok(Vec::new())
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(out.snapshots, 3);
}

#[path = "queue_tests.rs"]
mod queues;
