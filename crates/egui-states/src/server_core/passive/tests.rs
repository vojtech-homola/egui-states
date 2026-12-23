//! Marking and taking of passive slots, without sockets: a test hub registers
//! connections and advances their per-connection cursors as their tasks would.

use std::collections::HashMap;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures_util::FutureExt;

use super::*;
use crate::protocol::data::{DataType, MultiDataHeader};
use crate::protocol::image::{ImageMultiHeader, ImageType};
use crate::protocol::{FastVec, ServerHeader};
use crate::server_core::net::sender::{MessageSender, SenderData};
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

/// A passive connection paired with its private per-state cursors.
struct TestViewer {
    conn: Arc<PassiveConn>,
    cursors: Vec<Cursor>,
}

impl TestViewer {
    fn is_dirty(&self, states: &States, index: usize) -> bool {
        self.cursors[index].is_dirty(states.slot(index))
    }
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

    fn join(&self) -> TestViewer {
        let conn = self.hub.join(viewer());
        let cursors = self
            .hub
            .states()
            .iter()
            .map(|s| Cursor::new(s.kind))
            .collect();
        TestViewer { conn, cursors }
    }

    fn leave(&self, viewer: &TestViewer) {
        self.hub.leave(&viewer.conn);
    }

    fn state(&self, index: usize) -> Arc<dyn PassiveSync> {
        self.hub.states()[index].state().unwrap()
    }

    fn slot(&self, index: usize) -> &StateSlot {
        &self.hub.states()[index].slot
    }

    /// One unit of `index` for `viewer`, returning the full `Turn` and whether
    /// more units remain.
    fn take_turn(&self, viewer: &mut TestViewer, index: usize) -> (Turn, bool) {
        let mut out = Turn::default();
        let more = self
            .state(index)
            .take(self.slot(index), &mut viewer.cursors[index], &mut out)
            .unwrap();
        (out, more)
    }

    /// One unit of `index` for `viewer`, and whether more is owed.
    fn take(&self, viewer: &mut TestViewer, index: usize) -> (Frames, bool) {
        let (out, more) = self.take_turn(viewer, index);
        (out.messages, more)
    }

    /// Every unit `viewer` is owed of `index`, one per call.
    fn drain(&self, viewer: &mut TestViewer, index: usize) -> Vec<Frames> {
        let mut units = Vec::new();
        loop {
            let (out, more) = self.take(viewer, index);
            if !out.is_empty() {
                units.push(out);
            }
            if !more {
                return units;
            }
        }
    }

    /// Takes everything `viewer` is owed, as its task does once it has caught up.
    fn catch_up(&self, viewer: &mut TestViewer) {
        for index in 0..viewer.cursors.len() {
            self.drain(viewer, index);
        }
    }
}

fn image(value: u8) -> ImageData<'static> {
    let pixels: &'static [u8] = Box::leak(vec![value; 4].into_boxed_slice());
    ImageData::packed(pixels, [2, 2], ImageType::Gray)
}

fn two_bytes(value: u16) -> Bytes {
    Bytes::copy_from_slice(&value.to_le_bytes())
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

/// A change makes the cursor dirty and wakes a waiting task once; a second
/// change before another task sleeps does not wake again. Draining catches the
/// cursor up to the newest content (matching a fresh viewer), and a later
/// change makes it dirty again. The same for every state kind.
#[test]
fn a_change_flags_the_slot_and_wakes_once() {
    let states = States::new();
    let mut viewer = states.join();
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
    for index in 0..viewer.cursors.len() {
        assert!(viewer.is_dirty(&states, index));
    }
    states.catch_up(&mut viewer);

    for (index, change) in &changes {
        let index = *index;
        let mut notified = pin!(states.hub.wake.notified());
        notified.as_mut().enable();
        states.hub.waiters.fetch_add(1, Ordering::SeqCst);

        change(1);
        assert!(viewer.is_dirty(&states, index), "state {index}");
        assert!(notified.as_mut().now_or_never().is_some(), "state {index}");
        assert_eq!(states.hub.waiters.load(Ordering::Acquire), 0);

        // Second change without a registered waiter does not fire wake again.
        let mut second = pin!(states.hub.wake.notified());
        second.as_mut().enable();
        change(2);
        assert!(second.as_mut().now_or_never().is_none(), "state {index}");

        let mut units = states.drain(&mut viewer, index);
        assert!(!viewer.is_dirty(&states, index), "state {index}");
        let mut fresh = states.join();
        let mut expected = states.drain(&mut fresh, index);
        if index == IMAGES || index == MULTI || index == MULTI_TAKE {
            // Only the changed key is owed, not the reset before it.
            expected.remove(0);
        }
        if index == DATA_TAKE || index == MULTI_TAKE {
            // Both takes are delivered, the second is the cached one.
            assert_eq!(units.len(), 2, "state {index}");
            units.remove(0);
        }
        assert_eq!(bytes(&units), bytes(&expected), "state {index}");
        states.leave(&fresh);

        let mut third = pin!(states.hub.wake.notified());
        third.as_mut().enable();
        states.hub.waiters.fetch_add(1, Ordering::SeqCst);
        change(3);
        assert!(viewer.is_dirty(&states, index), "state {index}");
        assert!(third.as_mut().now_or_never().is_some(), "state {index}");
        states.catch_up(&mut viewer);
    }
}

/// A value take keeps nothing: a new round is empty and catches the cursor up;
/// later takes are queued and all sent in one turn.
#[test]
fn a_value_take_round_is_empty_and_its_takes_are_queued() {
    let states = States::new();
    let mut viewer = states.join();
    let (out, more) = states.take(&mut viewer, TAKE);
    assert!(out.is_empty() && !more);
    assert!(!viewer.is_dirty(&states, TAKE));
    states.take.set(Bytes::from_static(&[1]), false).unwrap();
    states.take.set(Bytes::from_static(&[2]), true).unwrap();
    let (out, more) = states.take(&mut viewer, TAKE);
    assert_eq!(out.len(), 2);
    assert!(!more);
    assert!(!viewer.is_dirty(&states, TAKE));
}

/// Uncached and cached takes and removals reach a passive client through the
/// shared journal, without starting a new cache round.
#[test]
fn takes_and_removals_are_queued_without_a_new_round() {
    let states = States::new();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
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
        let slot::SlotInner::Takes(t) = &states.slot(index).inner else {
            unreachable!()
        };
        let Cursor::Takes(tc) = &viewer.cursors[index] else {
            unreachable!()
        };
        let j = t.journal.lock();
        assert!(tc.seq >= j.round_seq, "state {index} triggered a new round");
        assert_eq!(j.queue.len(), 2, "state {index}");
    }
}

/// A client write that "the server wins" drops is not stored, so it does not
/// advance the slot; one that is stored does.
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
    let _conn = hub.join(viewer());
    let slot = &hub.states()[0].slot;
    let mut cursor = Cursor::new(Kind::Snapshot);
    value.take(slot, &mut cursor, &mut Turn::default()).unwrap();
    // The server's set waits for the client's acknowledgement.
    crate::server_core::server::SyncTrait::sync(&*value).unwrap();
    value.acknowledge();
    value.set(Bytes::from_static(&[1]), false).unwrap();
    value.take(slot, &mut cursor, &mut Turn::default()).unwrap();
    assert!(!cursor.is_dirty(slot));

    value
        .update_value(1, false, Bytes::from_static(&[2]))
        .unwrap();
    assert!(!cursor.is_dirty(slot), "a dropped write flagged");
    value.acknowledge();
    value
        .update_value(1, false, Bytes::from_static(&[3]))
        .unwrap();
    assert!(cursor.is_dirty(slot), "a stored write did not flag");
}

/// A captured snapshot is encoded after the storage lock is released: the
/// producers of the state wait only for the capture.
#[test]
fn a_captured_snapshot_is_encoded_after_the_storage_lock() {
    let storage = parking_lot::RwLock::new(Bytes::from_static(&[1]));
    let slot = StateSlot::new(Kind::Snapshot);
    let mut cursor = Cursor::new(Kind::Snapshot);
    let mut out = Turn::default();
    take_whole_captured(
        &slot,
        &mut cursor,
        || storage.try_read(),
        |value, _| Ok(Capture::snapshot(Bytes::clone(value))),
        |value| {
            assert!(storage.try_write().is_some(), "the storage is still locked");
            Ok(vec![(SenderData::Shared(value), false)])
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(out.snapshots, 1);
    assert!(!cursor.is_dirty(&slot));
}

/// Value and collection writes do not acquire a connection or cache lock.
#[test]
fn producers_never_wait_for_hub_conns_or_snapshot_cache() {
    let states = Arc::new(States::new());
    let _viewer = states.join();
    // Seed small collections.
    for v in 0..16u8 {
        states.list.append_item(Bytes::from(vec![v])).unwrap();
        states
            .map
            .set_item(Bytes::from(vec![v]), Bytes::from(vec![v]))
            .unwrap();
    }

    // Hold Hub::conns write lock, snapshot caches for VALUE/STATIC, and
    // the corresponding caches for LIST/MAP simultaneously.
    let conns_guard = states.hub.conns.write();
    let slot::SlotInner::Snapshot(val_slot) = &states.slot(VALUE).inner else {
        unreachable!()
    };
    let slot::SlotInner::Snapshot(static_slot) = &states.slot(STATIC).inner else {
        unreachable!()
    };
    let slot::SlotInner::Snapshot(list_slot) = &states.slot(LIST).inner else {
        unreachable!()
    };
    let slot::SlotInner::Snapshot(map_slot) = &states.slot(MAP).inner else {
        unreachable!()
    };
    let _g1 = val_slot.cache.lock();
    let _g2 = static_slot.cache.lock();
    let _g3 = list_slot.cache.lock();
    let _g4 = map_slot.cache.lock();

    let producer = {
        let states = states.clone();
        std::thread::spawn(move || {
            states.value.set(Bytes::from_static(&[1]), false).unwrap();
            states.statics.set(Bytes::from_static(&[2])).unwrap();
            states.data.set(u16_slice(&[1]), false).unwrap();
            states.multi.set(1, u16_slice(&[1]), false).unwrap();
            states.list.append_item(Bytes::from_static(&[9])).unwrap();
            states
                .map
                .set_item(Bytes::from_static(&[9]), Bytes::from_static(&[9]))
                .unwrap();
        })
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while !producer.is_finished() {
        assert!(
            Instant::now() < deadline,
            "a producer waited for Hub::conns or a held cache/burst mutex"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    producer.join().unwrap();
    drop(conns_guard);
}

/// A change of one key delivers only that key; a removed key is sent as its
/// removal. They come in the order they changed.
#[test]
fn keyed_states_flag_only_the_changed_key() {
    let states = States::new();
    let mut viewer = states.join();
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
    states.catch_up(&mut viewer);

    states.multi.add(2, u16_slice(&[9]), false).unwrap();
    states.multi.remove_index(3).unwrap();
    states.images.remove_index(1).unwrap();

    let units = states.drain(&mut viewer, MULTI);
    assert_eq!(units.len(), 2);
    assert!(matches!(
        header(&units[0][0].0),
        ServerHeader::MultiData(18, MultiDataHeader::Modify(2, _))
    ));
    assert!(matches!(
        header(&units[1][0].0),
        ServerHeader::MultiData(18, MultiDataHeader::Remove(3))
    ));
    let units = states.drain(&mut viewer, IMAGES);
    assert_eq!(units.len(), 1);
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

/// A keyed snapshot yields the reset alone, then one key per call, in the order
/// of the active synchronization. A key removed before its turn is sent as its
/// removal, a key added after the reset once, and a reset in between starts
/// over with a reset.
#[test]
fn a_keyed_snapshot_is_a_reset_then_one_key_per_call() {
    let states = States::new();
    for key in [5, 1, 3] {
        states
            .images
            .set_image(key, image(key as u8), None, false)
            .unwrap();
    }
    let mut viewer = states.join();
    let (reset, more) = states.take(&mut viewer, IMAGES);
    assert!(more);
    assert_eq!(reset.len(), 1);
    assert!(matches!(
        header(&reset[0].0),
        ServerHeader::ImageMulti(16, ImageMultiHeader::Reset)
    ));
    // The image collection's synchronization sends its keys ascending.
    let Cursor::Keyed(kc) = &viewer.cursors[IMAGES] else {
        unreachable!()
    };
    let queued: Vec<u32> = kc.pending.iter().copied().collect();
    assert_eq!(queued, [1, 3, 5]);

    states.images.remove_index(3).unwrap();
    states.images.set_image(9, image(9), None, false).unwrap();
    let keys = states
        .drain(&mut viewer, IMAGES)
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
    // The viewer never received key 3, so it needs no removal.
    assert_eq!(keys, [(1, false), (5, false), (9, false)]);

    // A reset between two keys starts over.
    states.images.reset_images().unwrap();
    states.images.set_image(2, image(2), None, false).unwrap();
    states.images.set_image(4, image(4), None, false).unwrap();
    let (first, _) = states.take(&mut viewer, IMAGES);
    assert!(matches!(
        header(&first[0].0),
        ServerHeader::ImageMulti(16, ImageMultiHeader::Reset)
    ));
    states.images.reset_images().unwrap();
    states.images.set_image(7, image(7), None, false).unwrap();
    let units = states.drain(&mut viewer, IMAGES);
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
    let mut fresh = states.join();
    let order = states
        .drain(&mut fresh, MULTI)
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

/// Cache space is bounded by the number of live keys even when a viewer stalls.
#[test]
fn key_churn_is_bounded_and_ends_equal_to_the_server() {
    let states = States::new();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    // The state holds 11 keys between a set and the removal after it.
    let bound = 11;
    for k in 0..100_000u32 {
        states.multi.set(k, u16_slice(&[1]), false).unwrap();
        states.images.set_image(k, image(1), None, false).unwrap();
        if k >= 10 {
            states.multi.remove_index(k - 10).unwrap();
            states.images.remove_index(k - 10).unwrap();
        }
        for index in [MULTI, IMAGES] {
            let slot::SlotInner::Keyed(slot) = &states.slot(index).inner else {
                unreachable!()
            };
            assert!(slot.cache.lock().entries.len() <= bound);
        }
    }
    for index in [MULTI, IMAGES] {
        let units = states.drain(&mut viewer, index);
        assert!(units.len() <= 1 + bound, "{} units", units.len());
        let mut fresh = states.join();
        let mut applied = HashMap::new();
        let mut expected = HashMap::new();
        apply_keyed(&mut applied, &units);
        apply_keyed(&mut expected, &states.drain(&mut fresh, index));
        states.leave(&fresh);
        assert_eq!(applied, expected);
        assert_eq!(expected.len(), 10);
    }
}

/// Applies the messages of a keyed state as a client does: a reset drops every
/// key, a removal one key, and a set replaces the key's content.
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

/// Debug builds catch a storage lock taken while a slot mutex is held.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "passive slot mutex is held")]
fn a_storage_lock_under_a_slot_lock_is_caught() {
    let states = States::new();
    let mut viewer = states.join();
    let slot::SlotInner::Snapshot(val_slot) = &states.slot(VALUE).inner else {
        unreachable!()
    };
    let _held = slot::lock_slot(&val_slot.cache);
    let _ = states.state(DATA).take(
        states.slot(DATA),
        &mut viewer.cursors[DATA],
        &mut Turn::default(),
    );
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
    List(Vec<u8>),
    Map(HashMap<Bytes, Bytes>),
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
        ServerHeader::Data(_, DataHeader::Drain(start, count, _)) => {
            data.drain(2 * start as usize..2 * (start + count) as usize);
            return;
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
        TransportType::Replace(start, count) => {
            data[2 * start as usize..2 * (start + count) as usize].copy_from_slice(elements);
        }
    }
}

/// Applies one unit of `index` to `applied`.
fn apply(applied: &mut Applied, index: usize, unit: &Frames) {
    if index == LIST {
        if !matches!(applied, Applied::List(_)) {
            *applied = Applied::List(Vec::new());
        }
        let Applied::List(list) = applied else {
            unreachable!()
        };
        for (message, _) in unit {
            queues::apply_vec(list, message);
        }
    } else if index == MAP {
        if !matches!(applied, Applied::Map(_)) {
            *applied = Applied::Map(HashMap::new());
        }
        let Applied::Map(map) = applied else {
            unreachable!()
        };
        queues::apply_map(map, unit);
    } else if index == DATA {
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

/// Producers change Data, DataMulti, Image, ImageMulti, Value, a list and a map
/// from eight threads while passive connections join, take what they are owed
/// and leave in a loop. Nothing deadlocks, and every connection that stays ends
/// with what the server holds.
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

/// Changes one item of the list and one of the map, which stay large enough to
/// be followed by their changes. Another thread may remove an item first.
fn change_collections(states: &States, random: &mut Random) {
    let value = |random: &mut Random| Bytes::from(vec![random.next(250) as u8]);
    let len = states.list.len();
    let index = random.next(len as u64) as usize;
    let _ = match random.next(6) {
        0 if len < 900 => states.list.insert_item(index, value(random)),
        1 if len < 900 => states.list.append_item(value(random)),
        2 | 3 if len > 600 => {
            let removed = states.list.remove_item(index);
            removed.map(drop).map_err(Into::into)
        }
        _ => states.list.set_item_py(index, value(random)),
    };
    let key = two_bytes(random.next(900) as u16);
    if random.next(3) == 0 && states.map.len() > 600 {
        let _ = states.map.remove_item(&key);
    } else {
        let _ = states.map.set_item(key, two_bytes(random.next(250) as u16));
    }
}

fn stress() {
    let states = Arc::new(States::new());
    let items = (0..700).map(|i| Bytes::from(vec![i as u8])).collect();
    states.list.set(items).unwrap();
    let items = (0..700).map(|i| (two_bytes(i), two_bytes(i))).collect();
    states.map.set(items).unwrap();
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
                        let key = random.next(100) as u32;
                        if random.next(4) == 0 {
                            let _ = states.multi.remove_index(key);
                        } else {
                            let _ = states.multi.set(key, u16_slice(&[v.into()]), false);
                        }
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
                        change_collections(&states, &mut random);
                    }
                }
            }
        }));
    }

    let indices = [VALUE, IMAGE, IMAGES, DATA, MULTI, LIST, MAP];
    let mut passives = Vec::new();
    for thread in 0..3u64 {
        let (states, running) = (states.clone(), running.clone());
        passives.push(std::thread::spawn(move || {
            let mut random = Random(0x1234_5678 ^ (thread + 1));
            loop {
                let mut viewer = states.join();
                let mut applied: [Applied; 7] = Default::default();
                let turns = random.next(50) + 1;
                for _ in 0..turns {
                    for (slot_idx, &index) in indices.iter().enumerate() {
                        if viewer.is_dirty(&states, index) {
                            let (out, _) = states.take(&mut viewer, index);
                            if !out.is_empty() {
                                apply(&mut applied[slot_idx], index, &out);
                            }
                        }
                    }
                }
                if !running.load(Ordering::Acquire) {
                    break (viewer, applied);
                }
                states.leave(&viewer);
            }
        }));
    }

    std::thread::sleep(Duration::from_secs(2));
    running.store(false, Ordering::Release);
    for producer in producers {
        producer.join().unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    for passive in passives {
        let (mut viewer, mut applied) = passive.join().unwrap();
        // The connection takes what it is still owed, as its task would.
        for (slot_idx, &index) in indices.iter().enumerate() {
            while viewer.is_dirty(&states, index) {
                assert!(Instant::now() < deadline, "the passive did not catch up");
                let (out, _) = states.take(&mut viewer, index);
                if !out.is_empty() {
                    apply(&mut applied[slot_idx], index, &out);
                }
            }
        }
        let mut fresh = states.join();
        for (slot_idx, &index) in indices.iter().enumerate() {
            let mut expected = Applied::Nothing;
            for unit in states.drain(&mut fresh, index) {
                apply(&mut expected, index, &unit);
            }
            assert_eq!(applied[slot_idx], expected, "state {index}");
        }
        states.leave(&fresh);
        states.leave(&viewer);
    }
}

/// Every snapshot is built with the slot mutex released, including a new round
/// of a take state.
#[cfg(debug_assertions)]
#[test]
fn snapshots_are_built_without_the_slot_lock() {
    let slot = StateSlot::new(Kind::Takes);
    let mut cursor = Cursor::new(Kind::Takes);
    let mut out = Turn::default();
    let more = take_takes(
        &slot,
        &mut cursor,
        || Some(()),
        |_| {
            slot::assert_no_slot_lock();
            Ok((Vec::new(), vec![1]))
        },
        |_, _| {
            slot::assert_no_slot_lock();
            Ok(Vec::new())
        },
        false,
        &mut out,
    )
    .unwrap();
    assert!(more, "the cached key is owed after the round");
    take_takes(
        &slot,
        &mut cursor,
        || Some(()),
        |_| unreachable!("a second round"),
        |_, _| {
            slot::assert_no_slot_lock();
            Ok(Vec::new())
        },
        false,
        &mut out,
    )
    .unwrap();

    let slot = StateSlot::new(Kind::Snapshot);
    let mut cursor = Cursor::new(Kind::Snapshot);
    take_whole_captured(
        &slot,
        &mut cursor,
        || Some(()),
        |_, _| Ok(Capture::snapshot(())),
        |_| {
            slot::assert_no_slot_lock();
            Ok(Vec::new())
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(out.snapshots, 3);
}

/// Many passive viewers joining or falling behind share a single encoded
/// snapshot per state without touching storage again.
#[test]
fn shared_snapshot_cache_serves_many_viewers_with_one_snapshot() {
    let states = States::new();
    states.value.set(Bytes::from_static(&[42]), false).unwrap();
    states.data.set(u16_slice(&[1, 2, 3, 4]), false).unwrap();
    states.image.set_image(image(7), None, false).unwrap();
    states
        .list
        .set(vec![Bytes::from_static(&[10]), Bytes::from_static(&[20])])
        .unwrap();
    states.images.set_image(1, image(9), None, false).unwrap();

    let mut viewers: Vec<TestViewer> = (0..10).map(|_| states.join()).collect();
    for index in [VALUE, DATA, IMAGE, LIST] {
        let mut total_snapshots = 0;
        let mut first_ptr = None;
        for viewer in &mut viewers {
            let (turn, more) = states.take_turn(viewer, index);
            assert!(!more);
            assert!(!turn.messages.is_empty());
            total_snapshots += turn.snapshots;
            let ptr = turn.messages[0].0.as_ptr();
            if let Some(expected) = first_ptr {
                assert_eq!(
                    ptr, expected,
                    "viewer did not reuse cached Bytes for state {index}"
                );
            } else {
                first_ptr = Some(ptr);
            }
        }
        assert_eq!(
            total_snapshots, 1,
            "state {index} built more than one snapshot"
        );
    }

    // Keyed state: each viewer gets its own Reset, then all 10 share key 1's cached snapshot.
    let mut key_snapshots = 0;
    let mut first_key_ptr = None;
    for viewer in &mut viewers {
        let (reset, more) = states.take_turn(viewer, IMAGES);
        assert!(more);
        assert_eq!(reset.snapshots, 1);
        let (key_turn, more) = states.take_turn(viewer, IMAGES);
        assert!(!more);
        key_snapshots += key_turn.snapshots;
        let ptr = key_turn.messages[0].0.as_ptr();
        if let Some(expected) = first_key_ptr {
            assert_eq!(ptr, expected, "keyed viewer did not reuse cached key Bytes");
        } else {
            first_key_ptr = Some(ptr);
        }
    }
    assert_eq!(
        key_snapshots, 1,
        "keyed state built more than one key snapshot"
    );
}

/// Leaving with the last passive connection clears cached snapshots and bases.
#[test]
fn disconnecting_last_passive_clears_slot_caches() {
    let states = States::new();
    let mut v1 = states.join();
    let v2 = states.join();
    states.value.set(Bytes::from_static(&[1]), false).unwrap();
    states.data.set(u16_slice(&[1, 2, 3]), false).unwrap();
    states.take(&mut v1, VALUE);

    // Leaving v1 while v2 remains keeps caches intact.
    states.leave(&v1);
    let slot::SlotInner::Snapshot(val_slot) = &states.slot(VALUE).inner else {
        unreachable!()
    };
    let slot::SlotInner::Snapshot(data_slot) = &states.slot(DATA).inner else {
        unreachable!()
    };
    assert!(val_slot.cache.lock().is_some());
    assert!(data_slot.cache.lock().is_some());

    // Leaving v2 (count -> 0) clears caches.
    states.leave(&v2);
    assert!(val_slot.cache.lock().is_none());
    assert!(data_slot.cache.lock().is_none());
}

/// A contended storage lock returns immediately with `blocked == true` and
/// leaves the cursor untouched so a later retry succeeds.
#[test]
fn contended_storage_lock_sets_blocked_without_sleeping() {
    let storage = parking_lot::RwLock::new(Bytes::from_static(&[5]));
    let slot = StateSlot::new(Kind::Snapshot);
    let mut cursor = Cursor::new(Kind::Snapshot);

    let _write = storage.write();
    let start = Instant::now();
    let mut out = Turn::default();
    let more = take_whole_captured(
        &slot,
        &mut cursor,
        || storage.try_read(),
        |v, _| Ok(Capture::snapshot(Bytes::clone(v))),
        |v| Ok(vec![(SenderData::Shared(v), false)]),
        &mut out,
    )
    .unwrap();
    assert!(start.elapsed() < Duration::from_millis(50));
    assert!(more);
    assert!(out.blocked);
    assert!(out.messages.is_empty());
    assert!(cursor.is_dirty(&slot));

    drop(_write);
    let mut out = Turn::default();
    let more = take_whole_captured(
        &slot,
        &mut cursor,
        || storage.try_read(),
        |v, _| Ok(Capture::snapshot(Bytes::clone(v))),
        |v| Ok(vec![(SenderData::Shared(v), false)]),
        &mut out,
    )
    .unwrap();
    assert!(!more);
    assert!(!out.blocked);
    assert_eq!(out.messages.len(), 1);
    assert!(!cursor.is_dirty(&slot));
}

/// Interleaved updates across different keys of a keyed state stay on the
/// delta fast path without triggering unnecessary snapshots.
#[test]
fn interleaved_keyed_updates_stay_on_delta_fast_path() {
    let states = States::new();
    for key in [1u32, 2u32] {
        states.multi.set(key, u16_slice(&[10]), false).unwrap();
    }
    let mut viewer = states.join();
    states.catch_up(&mut viewer);

    for step in 0..5u16 {
        states.multi.add(1, u16_slice(&[step]), false).unwrap();
        states
            .multi
            .add(2, u16_slice(&[100 + step]), false)
            .unwrap();
    }

    let mut total_snapshots = 0;
    let mut total_units = 0;
    loop {
        let (turn, more) = states.take_turn(&mut viewer, MULTI);
        total_snapshots += turn.snapshots;
        if !turn.messages.is_empty() {
            total_units += 1;
        }
        if !more {
            break;
        }
    }
    assert_eq!(total_units, 2, "one unit per changed key");
    assert_eq!(
        total_snapshots, 0,
        "interleaved keyed updates should not require snapshots"
    );
}

/// Single-client queue payloads stay compact on 64-bit platforms.
#[test]
fn sender_data_stays_compact() {
    assert!(
        std::mem::size_of::<SenderData>() <= 40,
        "SenderData grew to {} bytes",
        std::mem::size_of::<SenderData>()
    );
    assert!(
        std::mem::size_of::<FastVec<32>>() <= 40,
        "FastVec<32> grew to {} bytes",
        std::mem::size_of::<FastVec<32>>()
    );
    assert_eq!(
        std::mem::size_of::<Mirror>(),
        std::mem::size_of::<usize>(),
        "Mirror should stay pointer-sized"
    );
}

#[path = "queue_tests.rs"]
mod queues;

#[path = "model_tests.rs"]
mod model;
