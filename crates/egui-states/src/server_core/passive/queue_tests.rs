//! Bases, queued updates and takes of passive slots: the rules each mark
//! applies, and what a connection receives. A viewer that has not taken its
//! cursors yet stands for a gated passive client.

use std::sync::atomic::Ordering;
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

fn whole_journal(slot: &StateSlot) -> &slot::WholeSlot {
    let slot::SlotInner::Whole(w) = &slot.inner else {
        panic!("not a whole slot");
    };
    w
}

fn keyed_journal(slot: &StateSlot) -> &slot::KeyedSlot {
    let slot::SlotInner::Keyed(k) = &slot.inner else {
        panic!("not a keyed slot");
    };
    k
}

fn take_journal(slot: &StateSlot) -> &slot::TakeSlot {
    let slot::SlotInner::Takes(t) = &slot.inner else {
        panic!("not a take slot");
    };
    t
}

/// Whether `viewer` would miss the fast path of a whole state and fall back to
/// a snapshot.
fn whole_needs_snapshot(states: &States, viewer: &TestViewer, index: usize) -> bool {
    let w = whole_journal(states.slot(index));
    let Cursor::Whole(pos) = viewer.cursors[index] else {
        panic!("not a whole cursor");
    };
    if w.item_burst.load(Ordering::Acquire) {
        return true;
    }
    w.journal.lock().try_read(pos).is_none()
}

/// A set gives a base, which replaces any prior base and queue; updates after
/// a base are sent after it, in order, in the same unit; and the connection
/// ends on the server's data without taking a snapshot.
#[test]
fn a_set_gives_a_base_and_updates_follow_it_in_order() {
    let states = States::new();
    let mut viewer = states.join();
    states.data.set(u16_slice(&[1]), false).unwrap();
    assert!(
        whole_journal(states.slot(DATA))
            .journal
            .lock()
            .base
            .is_some()
    );
    assert!(!whole_needs_snapshot(&states, &viewer, DATA));
    states.data.add(u16_slice(&[2]), false).unwrap();
    assert_eq!(
        whole_journal(states.slot(DATA))
            .journal
            .lock()
            .updates
            .len(),
        1
    );
    // A newer set replaces the base and the queue.
    states.data.set(u16_slice(&[5]), false).unwrap();
    assert_eq!(
        whole_journal(states.slot(DATA))
            .journal
            .lock()
            .updates
            .len(),
        0
    );
    states.data.add(u16_slice(&[6]), false).unwrap();
    states.data.add(u16_slice(&[7]), false).unwrap();
    let units = states.drain(&mut viewer, DATA);
    assert_eq!(units.len(), 1, "the base and its updates are one unit");
    assert_eq!(units[0].len(), 3);
    assert_eq!(applied_data(&units), raw(&[5, 6, 7]));
    assert_eq!(states.hub.stats.counts().snapshots, 0);
}

/// An update for a viewer that has never received a base still falls back to a
/// snapshot that holds both the prior content and the update.
#[test]
fn an_update_without_a_base_still_converges_via_snapshot() {
    let states = States::new();
    states.data.set(u16_slice(&[1]), false).unwrap();
    let mut viewer = states.join();
    states.data.add(u16_slice(&[2]), false).unwrap();
    assert!(whole_needs_snapshot(&states, &viewer, DATA));
    let (turn, more) = states.take_turn(&mut viewer, DATA);
    assert!(!more);
    assert_eq!(turn.snapshots, 1);
    assert_eq!(applied_data(&[turn.messages]), raw(&[1, 2]));
}

/// A gated passive whose queue overflows gets one snapshot instead of the
/// updates, by count (image updates) and by the queue's bytes (a base's own
/// bytes do not count toward `updates_bytes`), and a pending base is dropped
/// with the overflow.
#[test]
fn an_overflowing_queue_falls_back_to_one_snapshot() {
    let states = States::new();
    states.image.set_image(image(0), None, false).unwrap();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    for v in 0..=UPDATE_QUEUE_LIMIT as u8 {
        states
            .image
            .update_image(&[0, 0], image(v), None, false, None, false)
            .unwrap();
    }
    assert!(whole_needs_snapshot(&states, &viewer, IMAGE));
    assert_eq!(states.hub.stats.counts().overflow_count, 1);
    let units = states.drain(&mut viewer, IMAGE);
    assert_eq!(units.len(), 1);
    assert!(matches!(
        header(&units[0][0].0),
        ServerHeader::Image(_, crate::protocol::image::ImageHeader::Set(..), _)
    ));

    // A base of 8 KiB, then replaces of 4 KiB each: 15 of them stay below
    // the floor of 64 KiB, the base not counted; the 16th reaches it.
    states
        .data
        .set(u16_slice(&elements(1, 4096)), false)
        .unwrap();
    for v in 0..15 {
        states
            .data
            .replace(u16_slice(&elements(v, 2048)), 0, false)
            .unwrap();
    }
    {
        let j = whole_journal(states.slot(DATA)).journal.lock();
        assert!(j.base.is_some());
        assert_eq!(j.updates.len(), 15);
    }
    assert!(!whole_needs_snapshot(&states, &viewer, DATA));
    states
        .data
        .replace(u16_slice(&elements(15, 2048)), 0, false)
        .unwrap();
    {
        let j = whole_journal(states.slot(DATA)).journal.lock();
        assert!(j.base.is_none(), "the base stayed after byte overflow");
    }
    assert!(whole_needs_snapshot(&states, &viewer, DATA));
    assert_eq!(states.hub.stats.counts().overflow_bytes, 1);
    let units = states.drain(&mut viewer, DATA);
    assert_eq!(units.len(), 1);
    let mut expected = elements(15, 2048);
    expected.extend(elements(1, 2048));
    assert_eq!(applied_data(&units), raw(&expected));
}

/// Below the floor a small state keeps queueing: one element added 32 times to
/// a buffer of two stays 32 queued updates.
#[test]
fn a_small_state_keeps_queueing_below_the_floor() {
    let states = States::new();
    states.data.set(u16_slice(&[1, 2]), false).unwrap();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    for v in 0..UPDATE_QUEUE_LIMIT as u16 {
        states.data.add(u16_slice(&[v]), false).unwrap();
    }
    assert!(!whole_needs_snapshot(&states, &viewer, DATA));
    assert_eq!(
        whole_journal(states.slot(DATA))
            .journal
            .lock()
            .updates
            .len(),
        UPDATE_QUEUE_LIMIT
    );
}

/// A pending base far larger than the state has become is dropped by the next
/// update: 8 MiB set, then removed down to 4 KiB.
#[test]
fn a_stale_base_is_dropped_when_the_state_shrank() {
    let states = States::new();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    let count = 4 << 20;
    states
        .data
        .set(u16_slice(&elements(3, count)), false)
        .unwrap();
    assert!(
        whole_journal(states.slot(DATA))
            .journal
            .lock()
            .base
            .is_some()
    );
    states.data.remove(2048, count - 2048, None, false).unwrap();
    assert!(
        whole_journal(states.slot(DATA))
            .journal
            .lock()
            .base
            .is_none()
    );
    assert!(whole_needs_snapshot(&states, &viewer, DATA));
    assert_eq!(states.hub.stats.counts().stale_base, 1);
}

/// A keyed slot collapses to a reset and every key when its keys' queues
/// together reach the state's size, though each key alone stays below its own
/// limit.
#[test]
fn a_keyed_slot_collapses_when_its_queues_together_reach_the_state() {
    let states = States::new();
    for key in 0..40 {
        states
            .multi
            .set(key, u16_slice(&elements(1, 512)), false)
            .unwrap();
    }
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    // 40 keys of 1 KiB: the state's limit is the floor, 64 KiB.
    for round in 0..2 {
        for key in 0..40 {
            // About 1 KiB per update: the 64th reaches 64 KiB.
            if round == 1 && key == 20 {
                assert_eq!(states.hub.stats.counts().keyed_collapse, 0);
            }
            states
                .multi
                .replace(key, 0, u16_slice(&elements(2, 512)), false)
                .unwrap();
        }
    }
    assert_eq!(states.hub.stats.counts().keyed_collapse, 1);
    let units = states.drain(&mut viewer, MULTI);
    assert_eq!(units.len(), 41, "a reset and the 40 keys");
}

/// A keyed cursor that finishes a large round, and a keyed journal that
/// collapses, free tables sized for many keys.
#[test]
fn a_keyed_slot_and_cursor_free_large_tables_once_empty_or_collapsed() {
    const KEYS: u32 = 1000;
    let small = |(a, b): (usize, usize)| a <= 64 && b <= 64;
    let states = States::new();
    for key in 0..KEYS {
        states.multi.set(key, u16_slice(&[1]), false).unwrap();
    }
    let mut viewer = states.join();
    let (_, more) = states.take(&mut viewer, MULTI);
    assert!(more, "the reset owes every key");
    {
        let Cursor::Keyed(kc) = &viewer.cursors[MULTI] else {
            unreachable!()
        };
        assert!(kc.pending.capacity() >= KEYS as usize);
        assert!(kc.pending_set.capacity() >= KEYS as usize);
    }
    states.drain(&mut viewer, MULTI);
    {
        let Cursor::Keyed(kc) = &viewer.cursors[MULTI] else {
            unreachable!()
        };
        let cap = (kc.pending.capacity(), kc.pending_set.capacity());
        assert!(small(cap), "cursor kept room after the round: {cap:?}");
    }

    for key in 0..KEYS {
        states
            .multi
            .replace(key, 0, u16_slice(&[2]), false)
            .unwrap();
    }
    {
        let j = keyed_journal(states.slot(MULTI)).journal.lock();
        assert!(j.keys.capacity() >= KEYS as usize);
    }
    states.multi.reset().unwrap();
    {
        let j = keyed_journal(states.slot(MULTI)).journal.lock();
        let cap = (j.keys.capacity(), j.log.capacity());
        assert!(small(cap), "journal kept room after a reset: {cap:?}");
    }
}

/// A set that keeps the stored header of a state with a header type does not
/// describe the data alone, and a forced image update without a header needs
/// the stored one: both clear the journal so viewers take a snapshot.
#[test]
fn incomplete_encodings_force_a_snapshot() {
    let hub = Hub::new();
    let (sender, _receiver) = MessageSender::new();
    let connected = Arc::new(AtomicBool::new(false));
    let data = Data::mirrored(
        "root.data".into(),
        30,
        DataType::U16,
        Some(7),
        sender.clone(),
        connected.clone(),
        Mirror::new(0, Some(hub.clone())),
    );
    let image = Image::mirrored(
        "root.image".into(),
        31,
        Some(7),
        sender,
        connected,
        Mirror::new(1, Some(hub.clone())),
    );
    hub.install(&[
        (data.clone() as Arc<dyn PassiveSync>, Class::Bulk),
        (image.clone(), Class::Bulk),
    ]);
    let header = [1, 2];
    let with_header = |values: &'static [u16]| DataSlice {
        header: Some(&header),
        ..u16_slice(values)
    };
    data.set(with_header(&[1]), false).unwrap();
    image
        .set_image(super::image(1), Some(&header), false)
        .unwrap();
    let _conn = hub.join(viewer());
    let mut data_cursor = Cursor::new(Kind::Whole);
    let mut img_cursor = Cursor::new(Kind::Whole);
    let data_slot = &hub.states()[0].slot;
    let img_slot = &hub.states()[1].slot;
    let mut turn = Turn::default();
    data.take(data_slot, &mut data_cursor, &mut turn).unwrap();
    image.take(img_slot, &mut img_cursor, &mut turn).unwrap();

    data.set(with_header(&[2]), false).unwrap();
    let Cursor::Whole(pos) = data_cursor else {
        unreachable!()
    };
    assert!(
        whole_journal(data_slot)
            .journal
            .lock()
            .try_read(pos)
            .is_some(),
        "a complete set gives a base"
    );
    data.set(u16_slice(&[3]), false).unwrap();
    assert!(
        whole_journal(data_slot)
            .journal
            .lock()
            .try_read(pos)
            .is_none()
    );

    image
        .update_image(&[0, 0], super::image(2), None, false, None, false)
        .unwrap();
    let Cursor::Whole(img_pos) = img_cursor else {
        unreachable!()
    };
    assert!(
        whole_journal(img_slot)
            .journal
            .lock()
            .try_read(img_pos)
            .is_some(),
        "an update keeps the header"
    );
    image
        .update_image(&[0, 0], super::image(3), None, true, None, false)
        .unwrap();
    assert!(
        whole_journal(img_slot)
            .journal
            .lock()
            .try_read(img_pos)
            .is_none()
    );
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

/// Item changes of a collection reach a passive client that keeps up as items,
/// the same bytes as the active client's; a burst falls back to a snapshot
/// after `ITEM_QUEUE_LIMIT` of them, and the rest of the burst enters lock-free
/// burst mode. The active client's messages stay its own, as without passive
/// clients.
#[test]
fn an_item_burst_falls_back_early_and_the_active_messages_stay_its_own() {
    let hub = Hub::new();
    let (sender, mut receiver) = MessageSender::new();
    let connected = Arc::new(AtomicBool::new(true));
    let list = ValueList::mirrored(
        "root.list".into(),
        31,
        1,
        sender,
        connected,
        Mirror::new(0, Some(hub.clone())),
    );
    hub.install(&[(list.clone() as Arc<dyn PassiveSync>, Class::Small)]);
    let _conn = hub.join(viewer());
    let slot = &hub.states()[0].slot;
    let mut cursor = Cursor::new(Kind::Whole);
    list.take(slot, &mut cursor, &mut Turn::default()).unwrap();
    sent(&mut receiver);

    let item = |value: u8| Bytes::from(vec![value]);
    list.append_item(item(1)).unwrap();
    let mut out = Turn::default();
    list.take(slot, &mut cursor, &mut out).unwrap();
    assert_eq!(out.snapshots, 0);
    let active = sent(&mut receiver);
    assert_eq!(active.len(), 1);
    assert!(is_owned_sender_data(&active[0]));
    assert_eq!(bytes(&[out.messages]), [active[0].to_vec()]);

    for value in 0..ITEM_QUEUE_LIMIT as u8 {
        list.set_item_py(0usize, item(value)).unwrap();
    }
    assert_eq!(
        whole_journal(slot).journal.lock().updates.len(),
        ITEM_QUEUE_LIMIT
    );
    list.set_item_py(0usize, item(100)).unwrap();
    assert!(
        whole_journal(slot).item_burst.load(Ordering::Acquire),
        "the burst did not enter burst mode"
    );
    for value in 0..100 {
        list.set_item_py(0usize, item(value)).unwrap();
    }
    assert!(whole_journal(slot).item_burst.load(Ordering::Acquire));
    let active = sent(&mut receiver);
    assert_eq!(active.len(), ITEM_QUEUE_LIMIT + 101);
    assert!(
        active.iter().all(is_owned_sender_data),
        "the active client got a shared item message"
    );
    let mut out = Turn::default();
    list.take(slot, &mut cursor, &mut out).unwrap();
    assert_eq!(out.snapshots, 1);
    assert!(!whole_journal(slot).item_burst.load(Ordering::Acquire));
}

/// The active client and a passive one get the same bytes for a set and an
/// update: one encoding, shared.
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
    data.acknowledge();
    data.add(u16_slice(&[2]), false).unwrap();
    let active = sent(&mut receiver);
    assert_eq!(active.len(), 2);
    let j = whole_journal(slot).journal.lock();
    let passive = [&j.base.as_ref().unwrap()[0].0, &j.updates[0].1[0].0];
    for (active, passive) in active.iter().zip(passive) {
        let SenderData::Shared(active) = active else {
            panic!("the active client got its own copy");
        };
        assert_eq!(active.as_ptr(), passive.as_ptr());
    }
}

/// A gray image updated with an RGBA rectangle in parts of one row: the active
/// client gets one part per acknowledgement, the passive one queue entry with
/// every part, the same bytes, and no fallback.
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
    let mut cursor = Cursor::new(Kind::Whole);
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
    assert_eq!(whole_journal(slot).journal.lock().updates.len(), 1);
    let mut turn = Turn::default();
    image.take(slot, &mut cursor, &mut turn).unwrap();
    let passive = turn
        .messages
        .into_iter()
        .map(|(message, _)| message)
        .collect::<Vec<_>>();
    assert_eq!(passive, active);
    assert_eq!(hub.stats.counts().fallbacks(), 0);
}

/// The take journal drops its oldest take by count and by bytes, keeps the
/// controls and a single take larger than its byte bound.
#[test]
fn the_take_queue_drops_the_oldest_takes_and_keeps_controls() {
    let take = |len: usize| -> Update {
        Arc::from(vec![(Bytes::from(vec![0u8; len]), false)].into_boxed_slice())
    };
    let control = take(3);
    let slot = StateSlot::new(Kind::Takes);
    slot.mark_take(0, Some(&take(1)), false);
    slot.mark_take_control(TakeControl::Remove(9), Some(&control));
    for _ in 0..TAKE_QUEUE_LEN {
        slot.mark_take(0, Some(&take(2)), false);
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
    slot.mark_take(0, Some(&take(40 << 20)), false);
    slot.mark_take(0, Some(&take(40 << 20)), false);
    assert_eq!(
        take_journal(&slot).journal.lock().takes,
        1,
        "the bytes bound kept both"
    );
    let huge = take(TAKE_QUEUE_BYTES + 1);
    let (_, pending) = slot.mark_take(0, Some(&huge), false);
    assert_eq!(
        take_journal(&slot).journal.lock().takes,
        1,
        "the newest take was dropped"
    );
    assert_eq!(pending, huge[0].0.len());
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
    assert!(
        take_journal(states.slot(MULTI_TAKE))
            .journal
            .lock()
            .round_seq
            > cursor_seq
    );
    assert_eq!(states.hub.stats.counts().control_limit, 1);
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
    {
        let j = whole_journal(states.slot(DATA)).journal.lock();
        assert!(j.base.is_some());
        assert_eq!(j.updates.len(), 1);
    }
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
    assert!(whole_needs_snapshot(&states, &viewer, DATA));
    assert_eq!(states.hub.stats.counts().encoding_gap, 1);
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
fn apply_vec(list: &mut Vec<u8>, message: &[u8]) {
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

/// A passive client that keeps up gets the item messages of a list and a map,
/// not the whole collections.
#[test]
fn item_changes_of_collections_are_queued() {
    use crate::protocol::collections::{MapHeader, VecHeader};
    let states = States::new();
    states
        .list
        .set((0..4).map(|v| Bytes::from(vec![v])).collect())
        .unwrap();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    states.list.append_item(Bytes::from_static(&[9])).unwrap();
    states
        .list
        .set_item_py(0usize, Bytes::from_static(&[8]))
        .unwrap();
    states
        .list
        .insert_item(1usize, Bytes::from_static(&[7]))
        .unwrap();
    states.list.remove_item(2usize).unwrap();
    states
        .map
        .set_item(Bytes::from_static(&[1]), Bytes::from_static(&[2]))
        .unwrap();
    states.map.remove_item(&Bytes::from_static(&[1])).unwrap();
    let units = states.drain(&mut viewer, LIST);
    let headers = units
        .iter()
        .flatten()
        .map(|(message, _)| header(message))
        .collect::<Vec<_>>();
    assert!(matches!(
        headers[..],
        [
            ServerHeader::ValueVec(_, _, VecHeader::Add, _),
            ServerHeader::ValueVec(_, _, VecHeader::Set(0), _),
            ServerHeader::ValueVec(_, _, VecHeader::Insert(1), _),
            ServerHeader::ValueVec(_, _, VecHeader::Remove(2), _),
        ]
    ));
    let units = states.drain(&mut viewer, MAP);
    let headers = units
        .iter()
        .flatten()
        .map(|(message, _)| header(message))
        .collect::<Vec<_>>();
    assert!(matches!(
        headers[..],
        [
            ServerHeader::ValueMap(_, _, MapHeader::Set, _),
            ServerHeader::ValueMap(_, _, MapHeader::Remove, _),
        ]
    ));
    assert_eq!(states.hub.stats.counts().snapshots, 0);
}

/// A whole set of a list, and a queue that overflows, give a snapshot.
#[test]
fn a_whole_set_or_an_overflow_of_a_list_gives_a_snapshot() {
    let states = States::new();
    let mut viewer = states.join();
    states.catch_up(&mut viewer);
    for v in 0..=ITEM_QUEUE_LIMIT as u8 {
        states.list.append_item(Bytes::from(vec![v])).unwrap();
    }
    assert!(whole_needs_snapshot(&states, &viewer, LIST));
    states.catch_up(&mut viewer);
    states.list.append_item(Bytes::from_static(&[1])).unwrap();
    assert!(!whole_needs_snapshot(&states, &viewer, LIST));
    states.list.set(vec![Bytes::from_static(&[2])]).unwrap();
    assert!(whole_needs_snapshot(&states, &viewer, LIST));
    assert_eq!(
        whole_journal(states.slot(LIST))
            .journal
            .lock()
            .updates
            .len(),
        0
    );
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
