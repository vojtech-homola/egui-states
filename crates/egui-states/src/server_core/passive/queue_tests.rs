//! End-to-end cursor and event tests without sockets. A gated viewer
//! keeps its cursor while other viewers advance.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::*;
use crate::protocol::data::{DataMultiTakeHeader, DataTakeHeader};
use crate::server_core::net::sender::{MessageReceiver, SenderData};
use crate::server_core::server::{Acknowledge, SyncTrait};
use crate::server_core::states::data::DataSlice;

/// `count` `u16` elements of `value`.
fn elements(value: u16, count: usize) -> Vec<u16> {
    vec![value; count]
}

/// The elements a connection holds after it applied `units` of a `Data`.
fn applied_data(units: &[Frames]) -> Vec<u8> {
    let mut data = Vec::new();
    for (message, _) in units.iter().flatten() {
        apply_data(&mut data, message);
    }
    data
}

/// The elements of `values` as the storage keeps them.
fn raw(values: &[u16]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_ne_bytes())
        .collect()
}

/// A one-byte take operation.
fn take_slice(value: &[u8]) -> DataSlice<'_> {
    DataSlice {
        bytes: value,
        data_type: DataType::U8,
        header: None,
    }
}

/// What a client of a take state is told, message by message: `take K V`
/// (K is 0 for a `DataTake`), `remove K` or `reset`.
fn take_events(units: &[Frames]) -> Vec<String> {
    let mut events = Vec::new();
    for (message, _) in units.iter().flatten() {
        let (header, rest) = postcard::take_from_bytes::<ServerHeader>(message).unwrap();
        let take = |key: u32, header: DataTakeHeader| match header {
            DataTakeHeader::All(_, _, len, _) => {
                format!("take {key} {:?}", &rest[..len as usize])
            }
            _ => panic!("a split take in a test"),
        };
        events.push(match header {
            ServerHeader::DataTake(_, header, _) => take(0, header),
            ServerHeader::DataMultiTake(_, DataMultiTakeHeader::Modify(key, header, _)) => {
                take(key, header)
            }
            ServerHeader::DataMultiTake(_, DataMultiTakeHeader::Remove(key)) => {
                format!("remove {key}")
            }
            ServerHeader::DataMultiTake(_, DataMultiTakeHeader::Reset) => "reset".to_string(),
            _ => panic!("not a take message"),
        });
    }
    events
}

fn take_journal(slot: &StateSlot) -> &slot::TakeSlot {
    let slot::SlotInner::Takes(t) = &slot.inner else {
        panic!("not a take slot");
    };
    t
}

/// A queued message in a connected state's sender.
fn sent(receiver: &mut MessageReceiver) -> Vec<SenderData> {
    let mut messages = Vec::new();
    while let Ok(Some((message, _))) = receiver.try_recv() {
        messages.push(message);
    }
    messages
}

fn is_owned_sender_data(message: &SenderData) -> bool {
    !matches!(message, SenderData::Shared(_))
}

/// A complete set is serialized once for active and passive clients.
#[test]
fn the_active_and_a_passive_client_get_the_same_bytes() {
    let hub = Hub::new();
    let (sender, mut receiver) = MessageSender::new();
    let connected = Arc::new(AtomicBool::new(true));
    let data = Data::mirrored(
        "root.data".into(),
        30,
        DataType::U16,
        None,
        sender,
        connected,
        Mirror::new(0, Some(hub.clone())),
    );
    hub.install(&[(data.clone() as Arc<dyn PassiveSync>, Class::Bulk)]);
    data.sync().unwrap();
    data.acknowledge();
    let _conn = hub.join(viewer());
    let slot = &hub.states()[0].slot;
    sent(&mut receiver);
    data.set(u16_slice(&[1]), false).unwrap();
    let mut cursor = Cursor::new(Kind::Snapshot);
    let mut turn = Turn::default();
    data.take(slot, &mut cursor, &mut turn).unwrap();
    let active = sent(&mut receiver);
    let [SenderData::Shared(bytes)] = &active[..] else {
        panic!("expected shared set")
    };
    assert_eq!(bytes.as_ptr(), turn.messages[0].0.as_ptr());
}

/// The active connection retains its split transfer. A passive viewer reads
/// the resulting pixels in storage format in a single update.
#[test]
fn a_split_image_update_is_one_change_for_a_passive_client() {
    let hub = Hub::new();
    let (sender, mut receiver) = MessageSender::new();
    let connected = Arc::new(AtomicBool::new(true));
    let image = Image::mirrored(
        "root.image".into(),
        30,
        None,
        sender,
        connected,
        Mirror::new(0, Some(hub.clone())),
    );
    hub.install(&[(image.clone() as Arc<dyn PassiveSync>, Class::Bulk)]);
    let gray = vec![9u8; 16];
    image
        .set_image(
            ImageData::packed(&gray, [4, 4], ImageType::Gray),
            None,
            false,
        )
        .unwrap();
    image.sync().unwrap();
    image.acknowledge();
    let _conn = hub.join(viewer());
    let slot = &hub.states()[0].slot;
    let mut cursor = Cursor::new(Kind::Snapshot);
    let mut turn = Turn::default();
    image.take(slot, &mut cursor, &mut turn).unwrap();
    sent(&mut receiver);

    let rgba = vec![200u8; 4 * 4 * 4];
    let strips = ImageData::packed(&rgba, [4, 4], ImageType::ColorAlpha);
    image
        .update_image(&[0, 0], strips, None, false, Some(1), false)
        .unwrap();
    let mut active = Vec::new();
    for _ in 0..4 {
        let part = sent(&mut receiver);
        assert_eq!(part.len(), 1, "one part per acknowledgement");
        active.extend(part.into_iter().map(SenderData::into_bytes));
        image.acknowledge();
    }
    assert!(sent(&mut receiver).is_empty());

    let mut turn = Turn::default();
    image.take(slot, &mut cursor, &mut turn).unwrap();
    assert_eq!(active.len(), 4);
    assert_eq!(turn.messages.len(), 1);
    let (header, pixels) = postcard::take_from_bytes::<ServerHeader>(&turn.messages[0].0).unwrap();
    assert!(matches!(
        header,
        ServerHeader::Image(_, crate::protocol::image::ImageHeader::Update(_, _), _)
    ));
    assert_eq!(pixels, rgba);
    assert_eq!(turn.snapshots, 0);
}

/// The take journal drops its oldest take by count and by bytes, keeps the
/// controls and a single take larger than its byte bound.
#[test]
fn the_take_queue_drops_the_oldest_takes_and_keeps_controls() {
    let take = |len: usize| -> Update {
        Arc::from(vec![(Bytes::from(vec![0u8; len]), false)].into_boxed_slice())
    };
    let control = take(3);
    let viewers = AtomicUsize::new(1);
    let slot = StateSlot::new(Kind::Takes);
    slot.mark_take(0, Some(&take(1)), false, &viewers);
    slot.mark_take_control(TakeControl::Remove(9), Some(&control), &viewers);
    for _ in 0..TAKE_QUEUE_LEN {
        slot.mark_take(0, Some(&take(2)), false, &viewers);
    }
    // The first take was dropped; the control stays first.
    {
        let j = take_journal(&slot).journal.lock();
        assert_eq!(j.queue.len(), TAKE_QUEUE_LEN + 1);
        assert!(matches!(j.queue[0].1, slot::TakeRecord::Control { .. }));
        assert!(matches!(
            j.queue[1].1,
            slot::TakeRecord::Take { bytes: 2, .. }
        ));
    }

    let slot = StateSlot::new(Kind::Takes);
    slot.mark_take(0, Some(&take(40 << 20)), false, &viewers);
    slot.mark_take(0, Some(&take(40 << 20)), false, &viewers);
    assert_eq!(
        take_journal(&slot).journal.lock().takes,
        1,
        "the bytes bound kept both"
    );
    let huge = take(TAKE_QUEUE_BYTES + 1);
    let (_, pending) = slot.mark_take(0, Some(&huge), false, &viewers);
    assert_eq!(
        take_journal(&slot).journal.lock().takes,
        1,
        "the newest take was dropped"
    );
    assert_eq!(pending, huge[0].0.len());
}

#[test]
fn late_take_producers_cannot_refill_a_disconnected_journal() {
    let states = States::new();
    let viewer = states.join();
    let slot = states.slot(MULTI_TAKE);
    let viewers = &states.hub.count;
    let update: Update = Arc::from([(Bytes::from_static(&[5]), false)]);
    // Both producers passed Mirror's fast check but have yet to lock the journal.
    assert!(states.hub.wants_encoding());
    states.leave(&viewer);
    let seq = slot.seq();
    slot.mark_take(1, Some(&update), false, viewers);
    slot.mark_take_control(TakeControl::Remove(2), Some(&update), viewers);
    let j = take_journal(slot).journal.lock();
    assert!(j.queue.is_empty());
    assert_eq!(j.bytes, 0);
    assert_eq!(slot.seq(), seq);
}

/// All leading controls go in one turn, without a take behind them, and
/// together with the take that follows them.
#[test]
fn leading_controls_go_in_one_turn() {
    let states = States::new();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    states.multi_take.remove_index(1).unwrap();
    let (out, more) = states.take(&mut viewer, MULTI_TAKE);
    assert_eq!(take_events(&[out]), ["remove 1"]);
    assert!(!more);

    states.multi_take.remove_index(1).unwrap();
    states.multi_take.remove_index(2).unwrap();
    states
        .multi_take
        .set(3, take_slice(&[7]), false, false, false)
        .unwrap();
    states
        .multi_take
        .set(4, take_slice(&[8]), false, false, false)
        .unwrap();
    let (out, more) = states.take(&mut viewer, MULTI_TAKE);
    assert_eq!(take_events(&[out]), ["remove 1", "remove 2", "take 3 [7]"]);
    assert!(more);
}

/// Controls start a new round only beyond their limit.
#[test]
fn controls_start_a_new_round_only_beyond_their_limit() {
    let states = States::new();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    let Cursor::Takes(tc) = &viewer.cursors[MULTI_TAKE] else {
        unreachable!()
    };
    let cursor_seq = tc.seq;
    for key in 0..TAKE_CONTROL_LIMIT as u32 {
        states.multi_take.remove_index(key).unwrap();
    }
    assert!(
        take_journal(states.slot(MULTI_TAKE))
            .journal
            .lock()
            .round_seq
            <= cursor_seq
    );
    states.multi_take.remove_index(0).unwrap();
    // A viewer that received just the oldest control can still catch up.
    assert_eq!(
        take_journal(states.slot(MULTI_TAKE))
            .journal
            .lock()
            .round_seq,
        cursor_seq + 1
    );
    assert_eq!(states.hub.stats.counts().control_limit, 1);
}

/// Only viewers that missed an evicted removal need a reset. A current
/// viewer keeps its pending events and never sees a consumed take again.
#[test]
fn evicting_removals_only_resets_viewers_that_missed_them() {
    let states = States::new();
    let mut fast = states.join();
    let mut slow = states.join();
    states.catch_up(&mut fast);
    states.catch_up(&mut slow);
    states
        .multi_take
        .set(1, take_slice(&[5]), false, true, false)
        .unwrap();
    for viewer in [&mut fast, &mut slow] {
        assert_eq!(
            take_events(&states.drain(viewer, MULTI_TAKE)),
            ["take 1 [5]"]
        );
    }

    // Evict the cached take's payload, leaving only its recovery entry.
    for _ in 0..TAKE_QUEUE_LEN {
        states
            .multi_take
            .set(3, take_slice(&[6]), false, false, false)
            .unwrap();
    }
    states.drain(&mut fast, MULTI_TAKE);
    let slot = take_journal(states.slot(MULTI_TAKE));
    assert_eq!(slot.journal.lock().recovery.len(), 1);

    for _ in 0..TAKE_CONTROL_LIMIT {
        states.multi_take.remove_index(10).unwrap();
        assert_eq!(
            take_events(&states.drain(&mut fast, MULTI_TAKE)),
            ["remove 10"]
        );
    }
    states
        .multi_take
        .set(2, take_slice(&[7]), false, false, false)
        .unwrap();
    states.multi_take.remove_index(10).unwrap();
    assert_eq!(
        take_events(&states.drain(&mut fast, MULTI_TAKE)),
        ["take 2 [7]", "remove 10"]
    );
    assert_eq!(
        take_events(&states.drain(&mut slow, MULTI_TAKE)),
        ["reset", "take 1 [5]"]
    );
    let journal = slot.journal.lock();
    assert!(journal.recovery.is_empty());
    assert!(journal.cached.is_empty());
    assert_eq!(journal.controls, TAKE_CONTROL_LIMIT);
    assert_eq!(journal.takes, 1);
    assert_eq!(journal.queue.len(), TAKE_CONTROL_LIMIT + 1);
    let slot::TakeRecord::Take { bytes, .. } = &journal.queue[TAKE_CONTROL_LIMIT - 1].1 else {
        panic!("pending take was lost");
    };
    assert_eq!(journal.bytes, *bytes);
}

/// A burst of 65 removals does not resend a cached take a passive client that
/// keeps up already received.
#[test]
fn removals_do_not_resend_a_received_cached_take() {
    let states = States::new();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    states
        .multi_take
        .set(1, take_slice(&[5]), false, true, false)
        .unwrap();
    assert_eq!(
        take_events(&states.drain(&mut viewer, MULTI_TAKE)),
        ["take 1 [5]"]
    );
    for key in 10..75 {
        states.multi_take.remove_index(key).unwrap();
    }
    let events = take_events(&states.drain(&mut viewer, MULTI_TAKE));
    assert_eq!(events.len(), 65);
    assert!(events.iter().all(|event| event.starts_with("remove")));
}

/// A cached key still owed after a new round's reset is skipped once a newer
/// take of it, here an uncached one, superseded it.
#[test]
fn a_pending_cached_key_superseded_by_a_take_is_skipped() {
    let states = States::new();
    for key in [1, 2] {
        states
            .multi_take
            .set(key, take_slice(&[key as u8]), false, true, false)
            .unwrap();
    }
    let mut viewer = states.join();
    let (reset, _) = states.take(&mut viewer, MULTI_TAKE);
    assert_eq!(take_events(&[reset]), ["reset"]);
    states
        .multi_take
        .set(2, take_slice(&[9]), false, false, false)
        .unwrap();
    let mut events = take_events(&states.drain(&mut viewer, MULTI_TAKE));
    events.sort();
    assert_eq!(events, ["take 1 [1]", "take 2 [9]"]);
}

/// A blocking `ValueTake` set reaches a passive client while the active client
/// has not taken the one before it.
#[test]
fn a_blocking_value_take_reaches_a_passive_client_without_waiting() {
    let hub = Hub::new();
    let (sender, mut receiver) = MessageSender::new();
    let connected = Arc::new(AtomicBool::new(true));
    let take = ValueTakeCore::mirrored(
        "root.take".into(),
        30,
        1,
        sender,
        connected,
        Mirror::new(0, Some(hub.clone())),
    );
    hub.install(&[(take.clone() as Arc<dyn PassiveSync>, Class::Small)]);
    take.sync().unwrap();
    let _conn = hub.join(viewer());
    let slot = &hub.states()[0].slot;
    let mut cursor = Cursor::new(Kind::Takes);
    let mut turn = Turn::default();
    take.take(slot, &mut cursor, &mut turn).unwrap();
    take.set(Bytes::from_static(&[1]), true).unwrap();
    assert_eq!(sent(&mut receiver).len(), 1);
    // The active client has not taken the first one.
    let setting = take.clone();
    let second = std::thread::spawn(move || setting.set(Bytes::from_static(&[2]), true));
    let deadline = Instant::now() + Duration::from_secs(5);
    while take_journal(slot).journal.lock().queue.len() < 2 {
        assert!(Instant::now() < deadline, "the passive client waited");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!second.is_finished());
    assert!(sent(&mut receiver).is_empty());
    take.acknowledge();
    second.join().unwrap().unwrap();
    assert_eq!(sent(&mut receiver).len(), 1);
}

/// In a server with only passive clients a set and an update are encoded once,
/// for them, and reach them.
#[test]
fn a_passive_only_server_encodes_for_the_passive_clients() {
    let states = States::new();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    states.data.set(u16_slice(&[1]), false).unwrap();
    states.data.add(u16_slice(&[2]), false).unwrap();
    let units = states.drain(&mut viewer, DATA);
    assert_eq!(applied_data(&units), raw(&[1, 2]));
    assert_eq!(states.hub.stats.counts().snapshots, 0);
}

/// Single-client mode never builds a shared message: every producer of a
/// server without a hub queues messages of its own.
#[test]
fn single_client_mode_builds_no_shared_message() {
    let (sender, mut receiver) = MessageSender::new();
    let connected = Arc::new(AtomicBool::new(true));
    let s = || sender.clone();
    let c = || connected.clone();
    let data = Data::new("d".into(), 1, DataType::U16, None, s(), c());
    let multi = DataMulti::new("m".into(), 2, DataType::U16, None, s(), c());
    let image_state = Image::new("i".into(), 3, None, s(), c());
    let images = ImageMulti::new("im".into(), 4, None, s(), c());
    let data_take = DataTake::new("t".into(), 5, DataType::U8, None, s(), c());
    let multi_take = DataMultiTake::new("mt".into(), 6, DataType::U8, None, s(), c());
    let value_take = ValueTakeCore::new("vt".into(), 7, 1, s(), c());
    let value = ValueCore::new(
        "v".into(),
        8,
        1,
        Bytes::from_static(&[0]),
        s(),
        c(),
        SignalsManager::new(),
    );
    let statics = ValueStaticCore::new("s".into(), 9, 1, Bytes::from_static(&[0]), s(), c());
    let list = ValueList::mirrored("l".into(), 10, 1, s(), c(), Mirror::default());
    let map = ValueMap::mirrored("mp".into(), 11, 1, s(), c(), Mirror::default());
    value.sync().unwrap();
    data.sync().unwrap();
    multi.sync().unwrap();
    image_state.sync().unwrap();
    images.sync().unwrap();
    data_take.sync().unwrap();
    multi_take.sync().unwrap();
    value_take.sync().unwrap();
    let ack = || {
        data.acknowledge();
        multi.acknowledge_key(1);
        image_state.acknowledge();
        images.acknowledge_key(1);
        data_take.acknowledge();
        multi_take.acknowledge_key(1);
    };
    ack();
    data.set(u16_slice(&[1]), false).unwrap();
    multi.set(1, u16_slice(&[1]), false).unwrap();
    image_state.set_image(image(1), None, false).unwrap();
    images.set_image(1, image(1), None, false).unwrap();
    data_take.set(take_slice(&[1]), false, true, false).unwrap();
    multi_take
        .set(1, take_slice(&[1]), false, true, false)
        .unwrap();
    value_take.set(Bytes::from_static(&[1]), false).unwrap();
    ack();
    data.add(u16_slice(&[2]), false).unwrap();
    multi.add(1, u16_slice(&[2]), false).unwrap();
    image_state
        .update_image(&[0, 0], image(2), None, false, Some(1), false)
        .unwrap();
    images
        .update_image(1, &[0, 0], image(2), None, false, None, false)
        .unwrap();
    multi_take.remove_index(1).unwrap();
    multi_take.reset().unwrap();
    value.acknowledge();
    value.set(Bytes::from_static(&[1]), false).unwrap();
    statics.set(Bytes::from_static(&[1])).unwrap();
    list.append_item(Bytes::from_static(&[1])).unwrap();
    map.set_item(Bytes::from_static(&[1]), Bytes::from_static(&[1]))
        .unwrap();
    let messages = sent(&mut receiver);
    assert!(messages.len() >= 18, "{} messages", messages.len());
    assert!(
        messages.iter().all(is_owned_sender_data),
        "a shared message was built"
    );
}

/// Two producers alternate adds on one `Data` while a passive client keeps up;
/// the passive ends with the server's buffer, whose order is the storage's. The
/// same per key for two keys of a `DataMulti`.
#[test]
fn adds_reach_a_passive_client_in_storage_order() {
    let states = Arc::new(States::new());
    states.data.set(u16_slice(&[]), false).unwrap();
    for key in [1, 2] {
        states.multi.set(key, u16_slice(&[]), false).unwrap();
    }
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    let running = Arc::new(AtomicBool::new(true));
    let passive = {
        let (states, running) = (states.clone(), running.clone());
        std::thread::spawn(move || {
            let mut data = Vec::new();
            let mut keyed: HashMap<u32, Vec<u8>> = HashMap::new();
            let mut take = |states: &States, viewer: &mut TestViewer| {
                for unit in states.drain(viewer, DATA) {
                    for (message, _) in &unit {
                        apply_data(&mut data, message);
                    }
                }
                for unit in states.drain(viewer, MULTI) {
                    for (message, _) in &unit {
                        apply_multi_data(&mut keyed, message);
                    }
                }
            };
            while running.load(Ordering::Acquire) {
                take(&states, &mut viewer);
            }
            take(&states, &mut viewer);
            (data, keyed)
        })
    };
    let producers = (0..2u16)
        .map(|thread| {
            let states = states.clone();
            std::thread::spawn(move || {
                for i in 0..2000u16 {
                    let value = thread * 10_000 + i;
                    states.data.add(u16_slice(&[value]), false).unwrap();
                    states
                        .multi
                        .add(1 + u32::from(thread), u16_slice(&[value]), false)
                        .unwrap();
                    states.multi.add(1, u16_slice(&[value]), false).unwrap();
                }
            })
        })
        .collect::<Vec<_>>();
    for producer in producers {
        producer.join().unwrap();
    }
    running.store(false, Ordering::Release);
    let (data, keyed) = passive.join().unwrap();
    assert_eq!(states.data.get(|stored| stored.unwrap().to_vec()), data);
    for key in [1, 2] {
        let stored = states.multi.get(key, |stored| stored.unwrap().to_vec());
        assert_eq!(keyed[&key], stored, "key {key}");
    }
}

/// Applies a small `DataMulti` message as a client does.
fn apply_multi_data(keyed: &mut HashMap<u32, Vec<u8>>, message: &[u8]) {
    use crate::protocol::data::{DataHeader, HeaderUpdate, TransportType};
    let (header, rest) = postcard::take_from_bytes::<ServerHeader>(message).unwrap();
    match header {
        ServerHeader::MultiData(_, MultiDataHeader::Modify(key, header)) => {
            let DataHeader::All(_, transport, len, update) = header else {
                panic!("a split data message in a test");
            };
            let skip = match update {
                HeaderUpdate::Set(header) => header.size as usize,
                HeaderUpdate::Keep => 0,
            };
            let elements = &rest[skip..skip + len as usize];
            let data = keyed.entry(key).or_default();
            match transport {
                TransportType::Set(_) => *data = elements.to_vec(),
                TransportType::Add(_) => data.extend_from_slice(elements),
                TransportType::Replace(..) => panic!("no replace in this test"),
            }
        }
        ServerHeader::MultiData(_, MultiDataHeader::Remove(key)) => {
            keyed.remove(&key);
        }
        ServerHeader::MultiData(_, MultiDataHeader::Reset) => keyed.clear(),
        _ => panic!("not a data collection message"),
    }
}

/// A passive client writing an older base finishes it, then gets the newest
/// set; the set in between is skipped, and the slot never holds more than one
/// base.
#[test]
fn a_newer_set_during_a_base_in_flight_skips_the_ones_between() {
    let states = States::new();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    let size = 64 << 10;
    states
        .data
        .set(u16_slice(&elements(1, size)), false)
        .unwrap();
    // Base A is taken: the task is writing it.
    let (a, _) = states.take(&mut viewer, DATA);
    states
        .data
        .set(u16_slice(&elements(2, size)), false)
        .unwrap();
    states
        .data
        .set(u16_slice(&elements(3, size)), false)
        .unwrap();
    let units = states.drain(&mut viewer, DATA);
    assert_eq!(units.len(), 1);
    assert_eq!(applied_data(&[a]), raw(&elements(1, size)));
    assert_eq!(applied_data(&units), raw(&elements(3, size)));
    // One pending base of 128 KiB at most.
    assert!(states.hub.stats.counts().peak_pending < 2 * size * 2);
}

/// A passive client that joins and takes its first snapshot between a
/// producer's check for passive clients and its storage lock still ends with
/// the new content.
#[test]
fn the_encoding_gap_of_a_bulk_set_is_closed_by_the_flag() {
    let states = Arc::new(States::new());
    states.data.set(u16_slice(&[1]), false).unwrap();
    states.data.gap.arm();
    let setting = states.clone();
    let producer = std::thread::spawn(move || setting.data.set(u16_slice(&[2]), false));
    states.data.gap.reached.wait();
    let mut viewer = states.join();
    let first = states.drain(&mut viewer, DATA);
    assert_eq!(applied_data(&first), raw(&[1]));
    states.data.gap.release.set();
    producer.join().unwrap().unwrap();
    assert!(viewer.is_dirty(&states, DATA));
    assert_eq!(applied_data(&states.drain(&mut viewer, DATA)), raw(&[2]));
}

/// The same for a cached take, which reaches the passive client once, through
/// its snapshot.
#[test]
fn the_encoding_gap_of_a_cached_take_is_closed_by_the_flag() {
    let states = Arc::new(States::new());
    states.data_take.gap.arm();
    let setting = states.clone();
    let producer =
        std::thread::spawn(move || setting.data_take.set(take_slice(&[4]), false, true, false));
    states.data_take.gap.reached.wait();
    let mut viewer = states.join();
    assert!(states.drain(&mut viewer, DATA_TAKE).is_empty());
    states.data_take.gap.release.set();
    producer.join().unwrap().unwrap();
    assert_eq!(
        take_events(&states.drain(&mut viewer, DATA_TAKE)),
        ["take 0 [4]"]
    );
}

/// The order of a take slot: a cached take made before the first turn arrives
/// once, through the snapshot; later takes and controls follow in order; a
/// removal is not overtaken; a reset drops what was queued before it.
#[test]
fn a_take_entry_keeps_the_order_of_the_cache() {
    let states = States::new();
    states
        .multi_take
        .set(1, take_slice(&[0]), false, true, false)
        .unwrap();
    let mut viewer = states.join();
    states
        .multi_take
        .set(1, take_slice(&[1]), false, true, false)
        .unwrap();
    let mut events = take_events(&states.drain(&mut viewer, MULTI_TAKE));
    states
        .multi_take
        .set(1, take_slice(&[2]), false, true, false)
        .unwrap();
    states
        .multi_take
        .set(2, take_slice(&[3]), false, false, false)
        .unwrap();
    states.multi_take.remove_index(1).unwrap();
    events.extend(take_events(&states.drain(&mut viewer, MULTI_TAKE)));
    assert_eq!(
        events,
        [
            "reset",
            "take 1 [1]",
            "take 1 [2]",
            "take 2 [3]",
            "remove 1"
        ]
    );
    states
        .multi_take
        .set(4, take_slice(&[4]), false, false, false)
        .unwrap();
    states.multi_take.reset().unwrap();
    states
        .multi_take
        .set(3, take_slice(&[5]), false, true, false)
        .unwrap();
    assert_eq!(
        take_events(&states.drain(&mut viewer, MULTI_TAKE)),
        ["reset", "take 3 [5]"]
    );

    // A `DataTake` keeps the same order without keys.
    states
        .data_take
        .set(take_slice(&[0]), false, true, false)
        .unwrap();
    let mut viewer = states.join();
    states
        .data_take
        .set(take_slice(&[1]), false, true, false)
        .unwrap();
    let mut events = take_events(&states.drain(&mut viewer, DATA_TAKE));
    states
        .data_take
        .set(take_slice(&[2]), false, false, false)
        .unwrap();
    events.extend(take_events(&states.drain(&mut viewer, DATA_TAKE)));
    assert_eq!(events, ["take 0 [1]", "take 0 [2]"]);
}

/// A removal and a reset in the encoding gap trigger a new cache round, so a
/// passive client that took cached key 1 meanwhile ends without it.
#[test]
fn the_encoding_gap_of_take_controls_is_closed_by_the_flag() {
    for reset in [false, true] {
        let states = Arc::new(States::new());
        states
            .multi_take
            .set(1, take_slice(&[1]), false, true, false)
            .unwrap();
        states.multi_take.gap.arm();
        let removing = states.clone();
        let producer = std::thread::spawn(move || match reset {
            false => removing.multi_take.remove_index(1),
            true => removing.multi_take.reset(),
        });
        states.multi_take.gap.reached.wait();
        let mut viewer = states.join();
        let first = take_events(&states.drain(&mut viewer, MULTI_TAKE));
        assert_eq!(first, ["reset", "take 1 [1]"]);
        states.multi_take.gap.release.set();
        producer.join().unwrap().unwrap();
        let Cursor::Takes(tc) = &viewer.cursors[MULTI_TAKE] else {
            unreachable!()
        };
        assert!(
            take_journal(states.slot(MULTI_TAKE))
                .journal
                .lock()
                .round_seq
                > tc.seq
        );
        assert_eq!(
            take_events(&states.drain(&mut viewer, MULTI_TAKE)),
            ["reset"]
        );
    }
}

/// Applies a message of a list of one-byte items as a client does.
pub(super) fn apply_vec(list: &mut Vec<u8>, message: &[u8]) {
    use crate::protocol::collections::VecHeader;
    let (header, rest) = postcard::take_from_bytes::<ServerHeader>(message).unwrap();
    let ServerHeader::ValueVec(_, _, header, size) = header else {
        panic!("not a list message");
    };
    let payload = &rest[..size as usize];
    match header {
        VecHeader::All(_) => *list = payload.to_vec(),
        VecHeader::Set(index) => list[index as usize] = payload[0],
        VecHeader::Add => list.push(payload[0]),
        VecHeader::Remove(index) => {
            list.remove(index as usize);
        }
        VecHeader::Insert(index) => list.insert(index as usize, payload[0]),
        _ => panic!("a split list in a test"),
    }
}

#[test]
fn crossing_the_vector_threshold_keeps_every_edit() {
    for &(initial, pop_first) in &[(255, false), (257, false), (256, false), (257, true)] {
        let states = States::new();
        let mut viewer = states.join();
        states
            .list
            .set(vec![Bytes::from_static(&[1]); initial])
            .unwrap();
        let mut received = Vec::new();
        for (msg, _) in states.drain(&mut viewer, LIST).iter().flatten() {
            apply_vec(&mut received, msg);
        }
        assert_eq!(received, vec![1; initial]);
        if pop_first {
            states.list.remove_item(0usize).unwrap();
        }
        states
            .list
            .set_item_py(20usize, Bytes::from_static(&[99]))
            .unwrap();
        states.list.append_item(Bytes::from_static(&[2])).unwrap();
        let out = states.drain(&mut viewer, LIST);
        for (msg, _) in out.iter().flatten() {
            apply_vec(&mut received, msg);
        }
        let stored = states.list.get();
        let dirty = viewer.is_dirty(&states, LIST);
        assert_eq!(received.len(), stored.len());
        assert_eq!(
            received[20], stored[20][0],
            "viewer did not receive the last edit"
        );
        assert!(received.iter().zip(&stored).all(|(&x, y)| x == y[0]));
        assert!(!dirty);
    }
}
/// Inserts and removals reach a passive client in the list's order, while
/// producers change the list from two threads.
#[test]
fn inserts_and_removals_keep_the_lists_order() {
    let states = Arc::new(States::new());
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    let mut list = Vec::new();
    let producers = (0..2u8)
        .map(|thread| {
            let states = states.clone();
            std::thread::spawn(move || {
                for i in 0..500u32 {
                    let value = Bytes::from(vec![thread * 100 + (i % 100) as u8]);
                    match i % 3 {
                        0 | 1 => states.list.insert_item(0usize, value).unwrap(),
                        _ => {
                            let _ = states.list.remove_item(0usize);
                        }
                    }
                }
            })
        })
        .collect::<Vec<_>>();
    let mut done = false;
    while !done {
        done = producers.iter().all(std::thread::JoinHandle::is_finished);
        for unit in states.drain(&mut viewer, LIST) {
            for (message, _) in &unit {
                apply_vec(&mut list, message);
            }
        }
    }
    for producer in producers {
        producer.join().unwrap();
    }
    for unit in states.drain(&mut viewer, LIST) {
        for (message, _) in &unit {
            apply_vec(&mut list, message);
        }
    }
    let stored = states
        .list
        .get()
        .iter()
        .map(|item| item[0])
        .collect::<Vec<_>>();
    assert_eq!(list, stored);
}

/// A second edit can arrive after capture but before the old encoding is
/// published. It must remain visible even if there is no subsequent write.
#[test]
fn the_last_edit_during_encoding_is_never_consumed_by_the_earlier_capture() {
    let slot = StateSlot::new(Kind::Snapshot);
    let storage = parking_lot::RwLock::new(Bytes::from_static(&[1]));
    for joined in [false, true] {
        let mut cursor = Cursor::new(Kind::Snapshot);
        let mut take = |edit: bool| {
            let mut out = Turn::default();
            take_whole_captured(
                &slot,
                &mut cursor,
                || storage.try_read(),
                |v, _| Ok(Capture::snapshot(Bytes::clone(v))),
                |v| {
                    if edit {
                        let mut write = storage.write();
                        *write = Bytes::from_static(&[1, 2, 3]);
                        slot.change();
                    }
                    Ok(vec![(SenderData::Shared(v), false)])
                },
                &mut out,
            )
            .unwrap();
            out.messages[0].0.clone()
        };
        if joined {
            take(false);
        }
        {
            let mut write = storage.write();
            *write = Bytes::from_static(&[1, 2]);
            slot.change();
        }
        assert_eq!(&take(true)[..], &[1, 2]);
        assert_eq!(&take(false)[..], &[1, 2, 3]);
        assert!(!cursor.is_dirty(&slot));
    }
}

#[test]
fn evicting_cached_takes_recovers_only_the_keys_a_viewer_missed() {
    let states = States::new();
    let mut slow = states.join();
    let mut fast = states.join();
    states.catch_up(&mut fast);
    states.catch_up(&mut slow);
    let mut expected = Vec::new();
    for key in 0..(TAKE_QUEUE_LEN + 8) as u32 {
        states
            .multi_take
            .set(key, take_slice(&[42]), false, true, false)
            .unwrap();
        let event = format!("take {key} [42]");
        assert_eq!(
            take_events(&states.drain(&mut fast, MULTI_TAKE)),
            std::slice::from_ref(&event)
        );
        expected.push(event);
    }
    states
        .multi_take
        .set(99, take_slice(&[7]), false, false, false)
        .unwrap();
    expected.push("take 99 [7]".to_string());
    assert_eq!(take_events(&states.drain(&mut slow, MULTI_TAKE)), expected);
    assert_eq!(
        take_events(&states.drain(&mut fast, MULTI_TAKE)),
        ["take 99 [7]"]
    );
}

#[test]
fn rolling_typed_data_keeps_independent_block_and_append_positions() {
    let states = States::new();
    let mut slow = states.join();
    let mut fast = states.join();
    let mut expected = vec![0u16; 2048];
    states.data.set(u16_slice(&expected), false).unwrap();
    let mut a = applied_data(&states.drain(&mut fast, DATA));
    let mut b = applied_data(&states.drain(&mut slow, DATA));
    let mut random = Random(137);
    for step in 1..=600u16 {
        let offset = random.next(2045) as usize;
        let patch = [step; 3];
        states
            .data
            .replace(u16_slice(&patch), offset, false)
            .unwrap();
        expected[offset..offset + 3].copy_from_slice(&patch);
        let start = if step % 103 == 0 { 14 } else { 0 };
        states.data.remove(start, 2, None, false).unwrap();
        expected.drain(start..start + 2);
        states.data.add(u16_slice(&[step, step]), false).unwrap();
        expected.extend([step, step]);
        if step % 19 == 0 || step == 600 {
            for (msg, _) in states.drain(&mut slow, DATA).iter().flatten() {
                apply_data(&mut b, msg);
            }
            assert_eq!(b, raw(&expected));
        }
        let (out, _) = states.take_turn(&mut fast, DATA);
        assert_eq!(out.snapshots, usize::from(start != 0));
        for (msg, _) in &out.messages {
            apply_data(&mut a, msg);
        }
        assert_eq!(a, raw(&expected));
    }
}

#[test]
fn replacing_a_key_cannot_extend_the_previous_incarnation() {
    let states = States::new();
    let mut slow = states.join();
    let mut fast = states.join();
    states.multi.set(3, u16_slice(&[1]), false).unwrap();
    states.catch_up(&mut fast);
    states.catch_up(&mut slow);
    states.multi.remove_index(3).unwrap();
    states.multi.set(3, u16_slice(&[8]), false).unwrap();
    states.drain(&mut fast, MULTI);
    states.multi.add(3, u16_slice(&[9]), false).unwrap();
    let mut stale = HashMap::from([(3, raw(&[1]))]);
    for (msg, _) in states.drain(&mut slow, MULTI).iter().flatten() {
        apply_multi_data(&mut stale, msg);
    }
    assert_eq!(stale[&3], raw(&[8, 9]));
    states.multi.add(3, u16_slice(&[10]), false).unwrap();
    let (out, _) = states.take_turn(&mut fast, MULTI);
    let mut current = HashMap::from([(3, raw(&[8]))]);
    for (msg, _) in &out.messages {
        apply_multi_data(&mut current, msg);
    }
    assert_eq!(current[&3], raw(&[8, 9, 10]));
    assert_eq!(out.snapshots, 0);
}

#[test]
fn rolling_lists_and_map_replacements_invalidate_only_incompatible_baselines() {
    use crate::protocol::collections::MapHeader;
    let states = States::new();
    let mut viewer = states.join();
    let item = |n: u16| Bytes::copy_from_slice(&n.to_le_bytes());
    states
        .map
        .set((0..256).map(|k| (item(k), item(k))).collect())
        .unwrap();
    states
        .list
        .set(vec![Bytes::from_static(&[0]); 1024])
        .unwrap();
    states.catch_up(&mut viewer);
    states.map.set_item(item(2), item(7)).unwrap();
    states.map.set_item(item(256), item(8)).unwrap();
    assert_eq!(states.take_turn(&mut viewer, MAP).0.snapshots, 1);
    states.map.set_item(item(2), item(9)).unwrap();
    let (out, _) = states.take_turn(&mut viewer, MAP);
    assert_eq!(out.snapshots, 0);
    assert!(matches!(
        header(&out.messages[0].0),
        ServerHeader::ValueMap(_, _, MapHeader::Set, 4)
    ));
    assert!(out.messages[0].0.ends_with(&[2, 0, 9, 0]));
    states.map.remove_item(&item(2)).unwrap();
    states.map.set_item(item(2), item(12)).unwrap();
    assert_eq!(states.take_turn(&mut viewer, MAP).0.snapshots, 1);
    let mut applied = vec![0; 1024];
    for i in 1..=100 {
        states.list.remove_item(0usize).unwrap();
        states
            .list
            .set_item_py(23usize, Bytes::from(vec![i]))
            .unwrap();
        states.list.append_item(Bytes::from(vec![i])).unwrap();
        if i % 10 == 0 {
            let (out, _) = states.take_turn(&mut viewer, LIST);
            assert_eq!(out.snapshots, 0);
            for (m, _) in out.messages {
                apply_vec(&mut applied, &m);
            }
            assert!(
                applied
                    .iter()
                    .zip(states.list.get())
                    .all(|(&x, y)| x == y[0])
            );
            assert_eq!(applied.len(), 1024);
        }
    }
}

/// Applies the messages of a map of two-byte keys and values as a client does.
pub(super) fn apply_map(map: &mut HashMap<Bytes, Bytes>, frames: &Frames) {
    use crate::protocol::collections::MapHeader;
    for (message, _) in frames {
        let (header, rest) = postcard::take_from_bytes::<ServerHeader>(message).unwrap();
        let bytes = Bytes::copy_from_slice;
        match header {
            ServerHeader::ValueMap(_, _, MapHeader::All(_), _) => {
                *map = rest
                    .chunks(4)
                    .map(|item| (bytes(&item[..2]), bytes(&item[2..])))
                    .collect();
            }
            ServerHeader::ValueMap(_, _, MapHeader::Set, _) => {
                map.insert(bytes(&rest[..2]), bytes(&rest[2..]));
            }
            ServerHeader::ValueMap(_, _, MapHeader::Remove, _) => {
                map.remove(rest);
            }
            _ => panic!("not a whole map message"),
        }
    }
}

/// The states of a server with a list and a map of 1000 items, and a viewer
/// that has them.
fn large_collections() -> (States, TestViewer, Vec<u8>, HashMap<Bytes, Bytes>) {
    let states = States::new();
    let mut viewer = states.join();
    let items = (0..1000).map(|i| (two_bytes(i), two_bytes(i))).collect();
    states.map.set(items).unwrap();
    let items = (0..1000).map(|i| Bytes::from(vec![i as u8])).collect();
    states.list.set(items).unwrap();
    let (mut list, mut map) = (Vec::new(), HashMap::new());
    for (message, _) in states.take(&mut viewer, LIST).0 {
        apply_vec(&mut list, &message);
    }
    apply_map(&mut map, &states.take(&mut viewer, MAP).0);
    (states, viewer, list, map)
}

fn stored_list(states: &States) -> Vec<u8> {
    states.list.get().iter().map(|item| item[0]).collect()
}

#[test]
fn removals_and_inserts_anywhere_reach_a_viewer_as_changes() {
    let (states, mut viewer, mut list, mut map) = large_collections();
    for i in 0..20u16 {
        states
            .list
            .insert_item(500usize, Bytes::from(vec![i as u8]))
            .unwrap();
        states.list.remove_item(300usize).unwrap();
        states
            .map
            .set_item(two_bytes(2000 + i), two_bytes(i))
            .unwrap();
        states.map.remove_item(&two_bytes(100 + i)).unwrap();
        if i % 5 == 4 {
            let (out, _) = states.take_turn(&mut viewer, LIST);
            assert_eq!((out.snapshots, out.messages.len()), (0, 10));
            for (message, _) in &out.messages {
                apply_vec(&mut list, message);
            }
            assert_eq!(list, stored_list(&states));
            let (out, _) = states.take_turn(&mut viewer, MAP);
            assert_eq!((out.snapshots, out.messages.len()), (0, 10));
            apply_map(&mut map, &out.messages);
            assert_eq!(map, states.map.get());
        }
    }
}

#[test]
fn a_viewer_gets_only_the_last_of_repeated_changes() {
    let (states, mut viewer, mut list, mut map) = large_collections();
    for i in 0..100u8 {
        for index in 0..3usize {
            states
                .list
                .set_item_py(index, Bytes::from(vec![i]))
                .unwrap();
        }
        states
            .map
            .set_item(two_bytes(1), two_bytes(i.into()))
            .unwrap();
        states
            .map
            .set_item(two_bytes(5000), two_bytes(i.into()))
            .unwrap();
        states.map.remove_item(&two_bytes(5000)).unwrap();
    }
    // An item that moves separates the sets before it from the ones after.
    states.list.remove_item(1usize).unwrap();
    states
        .list
        .set_item_py(1usize, Bytes::from_static(&[7]))
        .unwrap();
    states.list.append_item(Bytes::from_static(&[8])).unwrap();
    states
        .list
        .set_item_py(1usize, Bytes::from_static(&[9]))
        .unwrap();
    // A set needs the insert it follows.
    states
        .list
        .insert_item(4usize, Bytes::from_static(&[5]))
        .unwrap();
    states
        .list
        .set_item_py(4usize, Bytes::from_static(&[6]))
        .unwrap();
    let (out, _) = states.take_turn(&mut viewer, LIST);
    assert_eq!((out.snapshots, out.messages.len()), (0, 8));
    for (message, _) in &out.messages {
        apply_vec(&mut list, message);
    }
    assert_eq!(list, stored_list(&states));
    let (out, _) = states.take_turn(&mut viewer, MAP);
    assert_eq!((out.snapshots, out.messages.len()), (0, 2));
    apply_map(&mut map, &out.messages);
    assert_eq!(map, states.map.get());
}

/// A log is bounded, so a viewer that stalls takes the state as it is. One
/// that keeps up does not notice.
#[test]
fn a_stalled_viewer_takes_a_snapshot_while_a_current_one_follows() {
    let (states, mut stalled, mut list, mut map) = large_collections();
    let mut current = states.join();
    states.catch_up(&mut current);
    for i in 0..2000u16 {
        states
            .list
            .insert_item(500usize, Bytes::from(vec![i as u8]))
            .unwrap();
        states.list.remove_item(300usize).unwrap();
        states
            .map
            .set_item(two_bytes(2000 + i), two_bytes(i))
            .unwrap();
        states.map.remove_item(&two_bytes(2000 + i)).unwrap();
        if i % 100 == 0 {
            for index in [LIST, MAP] {
                assert_eq!(states.take_turn(&mut current, index).0.snapshots, 0);
            }
        }
    }
    let (out, _) = states.take_turn(&mut stalled, LIST);
    assert_eq!((out.snapshots, out.messages.len()), (1, 1));
    apply_vec(&mut list, &out.messages[0].0);
    assert_eq!(list, stored_list(&states));
    let (out, _) = states.take_turn(&mut stalled, MAP);
    assert_eq!((out.snapshots, out.messages.len()), (1, 1));
    apply_map(&mut map, &out.messages);
    assert_eq!(map, states.map.get());
}

/// A viewer that missed more changes than the log of a keyed state holds finds
/// every changed and removed key by comparing them all.
#[test]
fn a_stalled_viewer_of_keyed_states_misses_no_key() {
    let states = States::new();
    for key in 0..100 {
        states.multi.set(key, u16_slice(&[1]), false).unwrap();
        states.images.set_image(key, image(1), None, false).unwrap();
    }
    let mut viewer = states.join();
    let mut replicas = [MULTI, IMAGES].map(|index| {
        let mut replica = HashMap::new();
        apply_keyed(&mut replica, &states.drain(&mut viewer, index));
        replica
    });
    for key in 0..50 {
        states.multi.remove_index(key).unwrap();
        states.images.remove_index(key).unwrap();
    }
    for _ in 0..5 {
        for key in 60..100 {
            states.multi.set(key, u16_slice(&[2]), false).unwrap();
            states.images.set_image(key, image(2), None, false).unwrap();
        }
    }
    for (replica, index) in replicas.iter_mut().zip([MULTI, IMAGES]) {
        let units = states.drain(&mut viewer, index);
        assert_eq!(units.len(), 90, "50 removals and 40 sets, each once");
        apply_keyed(replica, &units);
        let mut expected = HashMap::new();
        apply_keyed(&mut expected, &states.drain(&mut states.join(), index));
        assert_eq!(*replica, expected);
    }
}

/// Two keys that change after every delivery take one turn each, not the turns
/// of all the changes they had.
#[test]
fn keys_that_change_all_the_time_do_not_delay_the_others() {
    let states = States::new();
    let set = |key, value: u16| {
        states.multi.set(key, u16_slice(&[value]), false).unwrap();
        let pixels = image(value as u8);
        states.images.set_image(key, pixels, None, false).unwrap();
    };
    (0..3).for_each(|key| set(key, 0));
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    for value in 1..=30 {
        set(0, value);
        set(1, value);
    }
    set(2, 1);
    for index in [MULTI, IMAGES] {
        for expected in [0, 1, 2] {
            let (out, _) = states.take(&mut viewer, index);
            let key = key_of(&out[0].0).unwrap();
            assert_eq!(key, expected, "state {index}");
            set(key, 100);
        }
    }
}

#[test]
fn the_logs_keep_nothing_alive_once_the_last_viewer_left() {
    let (states, viewer, ..) = large_collections();
    let second = states.join();
    // Values the collections have no longer, only their logs.
    let change = || {
        let [listed, mapped] = [1, 2].map(|v| Bytes::from(vec![v, v]));
        states.list.set_item_py(5usize, listed.clone()).unwrap();
        states.list.set_item_py(6usize, two_bytes(0)).unwrap();
        states.list.set_item_py(5usize, two_bytes(0)).unwrap();
        states.map.set_item(two_bytes(5), mapped.clone()).unwrap();
        states.map.set_item(two_bytes(6), two_bytes(0)).unwrap();
        states.map.set_item(two_bytes(5), two_bytes(0)).unwrap();
        states.multi.set(5, u16_slice(&[1]), false).unwrap();
        states.images.set_image(5, image(1), None, false).unwrap();
        [listed, mapped]
    };
    let logged = |values: &[Bytes; 2]| {
        let [list, map] = values.each_ref().map(|value| !value.is_unique());
        let keys = [states.multi.logged(), states.images.logged()];
        [list, map, keys[0] > 0, keys[1] > 0]
    };
    let values = change();
    assert_eq!(logged(&values), [true; 4]);
    states.leave(&viewer);
    assert_eq!(logged(&values), [true; 4]);
    states.leave(&second);
    assert_eq!(logged(&values), [false; 4]);
    let values = change();
    assert_eq!(logged(&values), [false; 4], "nobody follows the changes");
}

/// The hub does not wait for a storage in use to free its log. The next change
/// does it instead, although the version stays as it is without viewers.
#[test]
fn a_log_in_use_as_the_last_viewer_leaves_is_freed_by_the_next_change() {
    let states = States::new();
    let change = |value| {
        states.multi.add(5, u16_slice(&[value]), false).unwrap();
        let pixels = image(value as u8);
        states
            .images
            .update_image(5, &[0, 0], pixels, None, false, None, false)
            .unwrap();
    };
    let logged = || [states.multi.logged(), states.images.logged()];
    states.multi.set(5, u16_slice(&[1]), false).unwrap();
    states.images.set_image(5, image(1), None, false).unwrap();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    change(2);
    assert_eq!(logged(), [1, 1]);
    states.multi.get(5, |_| {
        states.images.get_image(5, |_| states.leave(&viewer));
    });
    assert_eq!(logged(), [1, 1], "both were in use");
    change(3);
    assert_eq!(logged(), [0, 0]);
}

#[test]
fn frequently_replaced_cached_takes_never_reset_a_current_viewer() {
    let states = States::new();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    for i in 0..TAKE_CONTROL_LIMIT + 2 * TAKE_QUEUE_LEN {
        let key = (i % 8) as u32;
        states
            .multi_take
            .set(key, take_slice(&[42]), false, true, false)
            .unwrap();
        assert_eq!(
            take_events(&states.drain(&mut viewer, MULTI_TAKE)),
            [format!("take {key} [42]")]
        );
    }
    let j = take_journal(states.slot(MULTI_TAKE)).journal.lock();
    assert_eq!(j.controls, 0);
    assert!(j.recovery.is_empty());
    assert_eq!(j.cached.len(), 8);
}

#[test]
fn a_new_viewers_snapshot_does_not_replace_a_current_viewers_delta() {
    let states = States::new();
    states.data.set(u16_slice(&vec![1; 8192]), false).unwrap();
    let mut current = states.join();
    states.catch_up(&mut current);
    states.data.add(u16_slice(&[2]), false).unwrap();
    let mut newcomer = states.join();
    let full = states.drain(&mut newcomer, DATA);
    assert_eq!(applied_data(&full).len(), 8193 * 2);
    let (delta, _) = states.take_turn(&mut current, DATA);
    assert_eq!(delta.snapshots, 0);
    assert_eq!(delta.messages.len(), 1);
    assert!(delta.messages[0].0.len() < 32);
    let mut applied = raw(&vec![1; 8192]);
    apply_data(&mut applied, &delta.messages[0].0);
    assert_eq!(applied, applied_data(&full));
}

#[test]
fn sparse_data_edits_share_frames_and_preserve_every_range() {
    let states = States::new();
    let mut viewer = states.join();
    let mut expected = vec![0u16; 512 * 256];
    states.data.set(u16_slice(&expected), false).unwrap();
    states.catch_up(&mut viewer);
    for offset in (0..expected.len()).step_by(256) {
        expected[offset] = 77;
        states
            .data
            .replace(u16_slice(&[77]), offset, false)
            .unwrap();
    }
    let (out, _) = states.take_turn(&mut viewer, DATA);
    assert_eq!(out.snapshots, 0);
    assert_eq!(out.messages.len(), 512);
    let mut applied = vec![0; expected.len() * 2];
    for (message, _) in &out.messages {
        apply_data(&mut applied, message);
    }
    assert_eq!(applied, raw(&expected));
    assert_eq!(
        frames::frames(out.messages).len(),
        512usize.div_ceil(crate::protocol::MAX_MSG_COUNT)
    );
}

#[test]
fn a_changed_header_and_its_buffer_are_applied_in_one_operation() {
    use crate::protocol::data::{DataHeader, HeaderUpdate, TransportType};
    let hub = Hub::new();
    let (sender, _rx) = MessageSender::new();
    let data = Data::mirrored(
        "buffer".into(),
        45,
        DataType::U8,
        Some(7),
        sender,
        Arc::new(AtomicBool::new(false)),
        Mirror::new(0, Some(hub.clone())),
    );
    hub.install(&[(data.clone() as Arc<dyn PassiveSync>, Class::Bulk)]);
    let _conn = hub.join(viewer());
    let mut cursor = Cursor::new(Kind::Snapshot);
    let mut read = || {
        let mut out = Turn::default();
        data.take(&hub.states()[0].slot, &mut cursor, &mut out)
            .unwrap();
        assert_eq!(out.messages.len(), 1);
        out.messages.pop().unwrap().0
    };
    data.set(
        DataSlice {
            header: Some(&[1]),
            ..take_slice(&[0; 1024])
        },
        false,
    )
    .unwrap();
    read();

    // The append would go in a separate frame from the small replacement.
    data.replace(take_slice(&[42]), 0, false).unwrap();
    data.add(
        DataSlice {
            header: Some(&[2]),
            ..take_slice(&vec![1; 100_000])
        },
        false,
    )
    .unwrap();
    let message = read();
    let (header, bytes) = postcard::take_from_bytes::<ServerHeader>(&message).unwrap();
    assert!(matches!(
        header,
        ServerHeader::Data(
            _,
            DataHeader::All(_, TransportType::Set(101_024), _, HeaderUpdate::Set(_))
        )
    ));
    assert_eq!(&bytes[..2], &[2, 42]);
    assert_eq!(bytes.len(), 101_025);
    assert!(bytes[1025..].iter().all(|&b| b == 1));

    data.remove(0, 1, Some(&[3]), false).unwrap();
    data.add(take_slice(&[5]), false).unwrap();
    let message = read();
    let (_, bytes) = postcard::take_from_bytes::<ServerHeader>(&message).unwrap();
    assert_eq!(bytes[0], 3);
    assert_eq!(bytes.last(), Some(&5));

    // Even disjoint replacements can use one delta with a new header.
    data.replace(take_slice(&[8]), 900, false).unwrap();
    data.replace(
        DataSlice {
            header: Some(&[4]),
            ..take_slice(&[6])
        },
        5,
        false,
    )
    .unwrap();
    let message = read();
    let (header, bytes) = postcard::take_from_bytes::<ServerHeader>(&message).unwrap();
    assert!(matches!(
        header,
        ServerHeader::Data(
            _,
            DataHeader::All(_, TransportType::Replace(5, 896), _, HeaderUpdate::Set(_))
        )
    ));
    assert_eq!(&bytes[..2], &[4, 6]);
    assert_eq!(bytes.last(), Some(&8));
    assert!(bytes[2..896].iter().all(|&b| b == 0));
}

#[test]
fn image_bands_preserve_strides_and_headers_for_different_baselines() {
    use crate::protocol::data::HeaderUpdate;
    use crate::protocol::image::{ImageHeader, ImageUpdateHeader};
    let hub = Hub::new();
    let (sender, _rx) = MessageSender::new();
    let image = Image::mirrored(
        "picture".into(),
        45,
        Some(7),
        sender,
        Arc::new(AtomicBool::new(false)),
        Mirror::new(0, Some(hub.clone())),
    );
    hub.install(&[(image.clone() as Arc<dyn PassiveSync>, Class::Bulk)]);
    let _conn = hub.join(viewer());
    let mut fast = Cursor::new(Kind::Snapshot);
    let mut slow = Cursor::new(Kind::Snapshot);
    let read = |cur: &mut Cursor| {
        let mut out = Turn::default();
        image.take(&hub.states()[0].slot, cur, &mut out).unwrap();
        out
    };
    image
        .set_image(
            ImageData::packed(&[0; 64 * 8], [64, 8], ImageType::Gray),
            Some(&[1]),
            false,
        )
        .unwrap();
    read(&mut fast);
    read(&mut slow);
    let patch = [10, 11, 12, 13, 14, 15];
    image
        .update_image(
            &[31, 2],
            ImageData::packed(&patch, [3, 2], ImageType::Gray),
            Some(&[2]),
            false,
            None,
            false,
        )
        .unwrap();
    let out = read(&mut fast);
    assert_eq!(out.messages.len(), 1);
    let (h, payload) = postcard::take_from_bytes::<ServerHeader>(&out.messages[0].0).unwrap();
    assert!(matches!(
        h,
        ServerHeader::Image(
            45,
            ImageHeader::Update(
                ImageUpdateHeader::All([2, 31, 2, 3], HeaderUpdate::Set(_)),
                ImageType::Gray
            ),
            6
        )
    ));
    assert_eq!(payload, &[2, 10, 11, 12, 13, 14, 15]);
    image
        .update_image(
            &[3, 1],
            ImageData::packed(&[99], [1, 1], ImageType::Gray),
            None,
            false,
            None,
            false,
        )
        .unwrap();
    let out = read(&mut slow);
    // The unrelated top pixel must not carry the new header by itself.
    assert_eq!(out.messages.len(), 1);
    let mut pixels = [0; 64 * 8];
    let mut header = 1;
    for (msg, _) in out.messages {
        let (h, payload) = postcard::take_from_bytes::<ServerHeader>(&msg).unwrap();
        let ServerHeader::Image(
            _,
            ImageHeader::Update(ImageUpdateHeader::All([x, y, w, h], change), ImageType::Gray),
            _,
        ) = h
        else {
            panic!("expected a band")
        };
        let pixels_in = if let HeaderUpdate::Set(_) = change {
            header = payload[0];
            &payload[1..]
        } else {
            payload
        };
        for r in 0..h as usize {
            let start = (y as usize + r) * 8 + x as usize;
            pixels[start..start + w as usize]
                .copy_from_slice(&pixels_in[r * w as usize..(r + 1) * w as usize]);
        }
    }
    assert_eq!(header, 2);
    assert_eq!(pixels[3 * 8 + 1], 99);
    for row in 0..3 {
        let start = (31 + row) * 8 + 2;
        assert_eq!(pixels[start..start + 2], patch[2 * row..2 * row + 2]);
    }
    image.set_header(&[3]).unwrap();
    let header_only = read(&mut slow);
    assert!(matches!(
        super::header(&header_only.messages[0].0),
        ServerHeader::Image(_, ImageHeader::Header(_), 0)
    ));
    assert!(header_only.messages[0].0.ends_with(&[3]));
}

#[test]
fn the_last_disconnect_during_a_bulk_set_releases_the_encoding() {
    let states = Arc::new(States::new());
    let viewer = states.join();
    states.data.gap.arm();
    let setting = states.clone();
    let producer = std::thread::spawn(move || setting.data.set(u16_slice(&[42]), false));
    states.data.gap.reached.wait();
    states.leave(&viewer);
    states.data.gap.release.set();
    producer.join().unwrap().unwrap();
    let slot::SlotInner::Snapshot(state) = &states.slot(DATA).inner else {
        unreachable!()
    };
    assert!(state.cache.lock().is_none());
    let mut next = states.join();
    assert_eq!(applied_data(&states.drain(&mut next, DATA)), raw(&[42]));
}

#[test]
fn recovery_never_evicts_the_encoding_shared_by_current_viewers() {
    let states = States::new();
    states.data.set(u16_slice(&[0; 512]), false).unwrap();
    let mut first = states.join();
    let mut second = states.join();
    states.catch_up(&mut first);
    states.catch_up(&mut second);
    states.data.add(u16_slice(&[9]), false).unwrap();
    let delta = states.drain(&mut first, DATA);
    let mut joining = states.join();
    let snapshot = states.drain(&mut joining, DATA);
    assert_eq!(applied_data(&snapshot).len(), 1026);
    let reused = states.drain(&mut second, DATA);
    assert_eq!(delta[0][0].0.as_ptr(), reused[0][0].0.as_ptr());
}

#[test]
fn a_reset_during_encoding_cannot_repopulate_the_cache() {
    let slot = StateSlot::new(Kind::Snapshot);
    let mut cursor = Cursor::new(Kind::Snapshot);
    let mut out = Turn::default();
    take_whole_captured(
        &slot,
        &mut cursor,
        || Some(()),
        |_, _| Ok(Capture::snapshot(())),
        |()| {
            slot.replace(None, None, 0, &std::sync::atomic::AtomicUsize::new(1));
            Ok(vec![(SenderData::Shared(Bytes::from_static(&[42])), false)])
        },
        &mut out,
    )
    .unwrap();
    assert!(cursor.is_dirty(&slot));
    let slot::SlotInner::Snapshot(state) = &slot.inner else {
        unreachable!()
    };
    assert!(state.cache.lock().is_none());
}
