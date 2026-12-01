use parking_lot::RwLock;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;

use crate::event::Event;
use crate::protocol::{ServerHeader, check_value_size};
use crate::server_core::net::sender::{MessageSender, SenderData};
use crate::server_core::passive::{
    EntryCell, Kind, Mirror, PassiveSync, Turn, share, take_takes, take_whole_captured,
};
use crate::server_core::server::{Acknowledge, SyncTrait};
use crate::server_core::signals::SignalsManager;
use crate::server_core::transfer::Messages;

// Value --------------------------------------------------
/// What a [`ValueCore`] keeps under its lock.
struct ValueState {
    value: Bytes,
    /// The sends the client has not acknowledged yet. A change from the
    /// client is dropped while there are any.
    pending: usize,
    /// Whether the sync of the current connection has sent the value. Until
    /// then a `set` only stores: the sync sends what it stored.
    synced: bool,
}

pub(crate) struct ValueCore {
    pub(crate) name: String,
    id: u64,
    type_id: u32,
    value: RwLock<ValueState>,
    sender: MessageSender,
    connected: Arc<AtomicBool>,
    signals: SignalsManager,
    mirror: Mirror,
}

impl ValueCore {
    #[cfg(test)]
    pub(crate) fn new(
        name: String,
        id: u64,
        type_id: u32,
        value: Bytes,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
        signals: SignalsManager,
    ) -> Arc<Self> {
        Self::mirrored(
            name,
            id,
            type_id,
            value,
            sender,
            connected,
            signals,
            Mirror::default(),
        )
    }

    /// A value whose changes `mirror` reports to the passive clients.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn mirrored(
        name: String,
        id: u64,
        type_id: u32,
        value: Bytes,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
        signals: SignalsManager,
        mirror: Mirror,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            id,
            type_id,
            value: RwLock::new(ValueState {
                value,
                pending: 0,
                synced: false,
            }),
            sender,
            connected,
            signals,
            mirror,
        })
    }

    #[inline]
    fn store(&self, slot: &mut Bytes, value: Bytes, set_signals: bool) {
        if set_signals {
            let previous = std::mem::replace(slot, value.clone());
            self.signals.set_with_previous(self.id, value, previous);
        } else {
            *slot = value;
        }
    }

    pub(crate) fn update_value(
        &self,
        type_id: u32,
        signal: bool,
        value: Bytes,
    ) -> Result<(), String> {
        if type_id != self.type_id {
            return Err(format!("Type id mismatch for Value: {}", self.name));
        }

        let mut w = self.value.write();
        // A write dropped because the server wins is not stored, so no
        // passive client is told about it either.
        if w.pending == 0 {
            self.store(&mut w.value, value, signal);
            self.mirror.full();
        }

        Ok(())
    }

    #[inline]
    pub(crate) fn get(&self) -> Bytes {
        self.value.read().value.clone()
    }

    pub(crate) fn set(&self, value: Bytes, set_signals: bool) -> Result<(), String> {
        // checked even when disconnected, otherwise the value would be sent by sync()
        check_value_size(&self.name, value.len())?;

        // Serialized before the lock is taken; a disconnected server skips it.
        let message = match self.connected.load(Ordering::Acquire) {
            true => Some(ServerHeader::serialize_value(
                self.id,
                self.type_id,
                &value,
            )?),
            false => None,
        };

        let mut w = self.value.write();
        // A connection that has not synced this value yet gets it from the
        // sync. Sending here as well would put two messages behind the one
        // send the sync counts, so a change from the client would be
        // accepted while the second is still on its way.
        if let Some(message) = message.filter(|_| w.synced) {
            w.pending += 1;
            // Sent before the value is stored, but under the same lock, so
            // the client and the signal consumers observe one order: message
            // first.
            self.sender.send(message);
        }
        self.store(&mut w.value, value, set_signals);
        self.mirror.full();
        Ok(())
    }
}

impl Acknowledge for ValueCore {
    fn acknowledge(&self) {
        let mut w = self.value.write();
        w.pending = w.pending.saturating_sub(1);
    }

    fn reset(&self) {
        // Nothing in flight survives a disconnect, and the next connection
        // starts with a sync.
        let mut w = self.value.write();
        w.pending = 0;
        w.synced = false;
    }
}

impl ValueCore {
    /// The synchronization of `value`: the one message that gives a client
    /// the stored value. It touches no connection bookkeeping.
    fn sync_messages(&self, value: &Bytes) -> Result<Messages, ()> {
        let data = ServerHeader::serialize_value(self.id, self.type_id, value).map_err(|_| ())?;
        Ok(vec![(data.into(), false)])
    }
}

impl PassiveSync for ValueCore {
    fn kind(&self) -> Kind {
        Kind::Whole
    }

    fn take(&self, entry: &EntryCell, out: &mut Turn) -> Result<bool, ()> {
        // The value is cloned under its lock and encoded after it, so a
        // set waits for no encoding of a passive client.
        take_whole_captured(
            entry,
            |wait| self.value.try_read_for(wait),
            |w| w.value.clone(),
            |value| self.sync_messages(&value),
            out,
        )
    }
}

impl SyncTrait for ValueCore {
    fn sync(&self) -> Result<(), ()> {
        let mut w = self.value.write();
        let messages = self.sync_messages(&w.value)?;
        // Set, not added: this is the only message of the connection so far,
        // whatever an earlier connection left behind.
        w.pending = 1;
        w.synced = true;
        // Sent under the lock, as `set` does: a set made meanwhile follows
        // this value on the wire instead of being overtaken by it.
        self.sender.send_all(messages);
        Ok(())
    }
}

// ValueTake --------------------------------------------------
pub(crate) struct ValueTakeCore {
    // #[cfg_attr(not(feature = "python"), allow(dead_code))]
    pub(crate) name: String,
    id: u64,
    type_id: u32,
    event: Event,
    lock: RwLock<()>,
    sender: MessageSender,
    connected: Arc<AtomicBool>,
    mirror: Mirror,
}

impl ValueTakeCore {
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

    /// A value take whose takes `mirror` hands to the passive clients.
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
            event: Event::new(),
            lock: RwLock::new(()),
            sender,
            connected,
            mirror,
        })
    }

    pub(crate) fn set(&self, value: Bytes, blocking: bool) -> Result<(), String> {
        check_value_size(&self.name, value.len())?;

        // Encoded once for the passive clients and the active one.
        let shared = match self.mirror.wants_encoding() {
            true => {
                let message =
                    ServerHeader::serialize_value_take(self.id, self.type_id, blocking, &value)?;
                Some(share(vec![(message.into(), false)]))
            }
            false => None,
        };

        if self.connected.load(Ordering::Acquire) {
            let message = match &shared {
                Some(shared) => SenderData::Shared(shared[0].0.clone()),
                None => {
                    ServerHeader::serialize_value_take(self.id, self.type_id, blocking, &value)?
                        .into()
                }
            };

            let _guard = self.lock.write();
            // Before this set waits for the active client, so the passive
            // clients get the take without waiting for the operator's UI.
            // A set made while another one waits takes the lock only after
            // it, so its take follows the previous take's acknowledgement,
            // as the active client's does: the active client may slow the
            // passive ones.
            self.mirror.take(0, shared.as_ref(), false);

            match blocking {
                true => self.event.wait_clear(),
                false => self.event.wait(),
            }
            if !self.connected.load(Ordering::Acquire) {
                return Ok(());
            }

            self.sender.send(message);
        } else if shared.is_some() {
            let _guard = self.lock.write();
            self.mirror.take(0, shared.as_ref(), false);
        }
        Ok(())
    }
}

impl Acknowledge for ValueTakeCore {
    fn acknowledge(&self) {
        self.event.set();
    }
}

/// A value take keeps nothing, so a new round sends nothing and needs no
/// lock: the setters' lock is held across the wait for the active client,
/// which a passive client must not wait for. The queued takes all go in one
/// turn.
impl PassiveSync for ValueTakeCore {
    fn kind(&self) -> Kind {
        Kind::Takes
    }

    fn take(&self, entry: &EntryCell, out: &mut Turn) -> Result<bool, ()> {
        take_takes(
            entry,
            |_| Some(()),
            |_| Ok((Vec::new(), Vec::new())),
            |_, _| Ok(Vec::new()),
            true,
            out,
        )
    }
}

impl SyncTrait for ValueTakeCore {
    fn sync(&self) -> Result<(), ()> {
        self.event.set();
        Ok(())
    }
}

// ValueStatic --------------------------------------------
pub(crate) struct ValueStaticCore {
    // #[cfg_attr(not(feature = "python"), allow(dead_code))]
    pub(crate) name: String,
    id: u64,
    type_id: u32,
    value: RwLock<Bytes>,
    sender: MessageSender,
    connected: Arc<AtomicBool>,
    mirror: Mirror,
    /// Pauses a set between its check of the connection and its send.
    #[cfg(test)]
    pub(crate) gap: crate::server_core::passive::GapHook,
}

impl ValueStaticCore {
    #[cfg(test)]
    pub(crate) fn new(
        name: String,
        id: u64,
        type_id: u32,
        value: Bytes,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Self::mirrored(
            name,
            id,
            type_id,
            value,
            sender,
            connected,
            Mirror::default(),
        )
    }

    /// A static whose changes `mirror` reports to the passive clients.
    pub(crate) fn mirrored(
        name: String,
        id: u64,
        type_id: u32,
        value: Bytes,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
        mirror: Mirror,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            id,
            type_id,
            value: RwLock::new(value),
            sender,
            connected,
            mirror,
            #[cfg(test)]
            gap: Default::default(),
        })
    }

    pub(crate) fn set(&self, value: Bytes) -> Result<(), String> {
        // checked even when disconnected, otherwise the value would be sent by sync()
        check_value_size(&self.name, value.len())?;

        if self.connected.load(Ordering::Acquire) {
            let message = ServerHeader::serialize_static(self.id, self.type_id, &value)?;
            #[cfg(test)]
            self.gap.pause();
            let mut w = self.value.write();

            *w = value;
            self.mirror.full();
            self.sender.send(message);
        } else {
            let mut w = self.value.write();
            *w = value;
            self.mirror.full();
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn get(&self) -> Bytes {
        self.value.read().clone()
    }
}

impl ValueStaticCore {
    /// The synchronization of `value`: the one message that gives a client
    /// the stored value.
    fn sync_messages(&self, value: &Bytes) -> Result<Messages, ()> {
        let data = ServerHeader::serialize_static(self.id, self.type_id, value).map_err(|_| ())?;
        Ok(vec![(data.into(), false)])
    }
}

impl PassiveSync for ValueStaticCore {
    fn kind(&self) -> Kind {
        Kind::Whole
    }

    fn take(&self, entry: &EntryCell, out: &mut Turn) -> Result<bool, ()> {
        // Cloned under the lock and encoded after it, as for a value.
        take_whole_captured(
            entry,
            |wait| self.value.try_read_for(wait),
            |w| Bytes::clone(w),
            |value| self.sync_messages(&value),
            out,
        )
    }
}

impl SyncTrait for ValueStaticCore {
    fn sync(&self) -> Result<(), ()> {
        let w = self.value.read();
        let messages = self.sync_messages(&w)?;
        // Sent under the lock; see `ValueCore::sync`.
        self.sender.send_all(messages);
        Ok(())
    }
}

// Signals --------------------------------------------
pub(crate) struct SignalCore {
    pub(crate) name: String,
    id: u64,
    type_id: u32,
    signals: SignalsManager,
}

impl SignalCore {
    pub(crate) fn new(name: String, id: u64, type_id: u32, signals: SignalsManager) -> Arc<Self> {
        Arc::new(Self {
            name,
            id,
            type_id,
            signals,
        })
    }

    pub(crate) fn set(&self, value: Bytes) {
        self.signals.set(self.id, value);
    }

    pub(crate) fn update_signal(&self, type_id: u32, value: Bytes) -> Result<(), String> {
        if type_id != self.type_id {
            return Err(format!("Type id mismatch for Signal: {}", self.name));
        }

        self.signals.set(self.id, value);
        Ok(())
    }
}

#[cfg(all(test, feature = "server"))]
mod tests {
    use super::*;
    use crate::protocol::VALUE_MAX_SIZE;
    use crate::server_core::net::sender::{MessageReceiver, SenderData, plain};

    const ID: u64 = 40;
    const TYPE_ID: u32 = 7;

    fn b(value: &str) -> Bytes {
        Bytes::copy_from_slice(value.as_bytes())
    }

    fn value(connected: bool) -> (Arc<ValueCore>, SignalsManager, MessageReceiver) {
        let (sender, receiver) = MessageSender::new();
        let signals = SignalsManager::new();
        signals.set_register(ID, true, true);
        let value = ValueCore::new(
            "root.value".into(),
            ID,
            TYPE_ID,
            b("initial"),
            sender,
            Arc::new(AtomicBool::new(connected)),
            signals.clone(),
        );
        (value, signals, receiver)
    }

    /// A value whose connection has synced it and acknowledged the sync.
    fn synced_value() -> (Arc<ValueCore>, SignalsManager, MessageReceiver) {
        let (value, signals, mut receiver) = value(true);
        value.sync().unwrap();
        next_message(&mut receiver);
        value.acknowledge();
        (value, signals, receiver)
    }

    /// Returns the header and payload of the next queued server message.
    fn next_message(receiver: &mut MessageReceiver) -> (ServerHeader, Vec<u8>) {
        let (message, _) = receiver
            .try_recv()
            .expect("expected a queued message")
            .expect("expected a message, not a close request");
        let bytes = message.into_bytes();
        let (header, payload) = postcard::take_from_bytes::<ServerHeader>(&bytes).unwrap();
        (header, payload.to_vec())
    }

    #[test]
    fn client_update_is_ignored_while_a_server_send_is_unacknowledged() {
        let (value, signals, mut receiver) = synced_value();
        value.set(b("server"), false).unwrap();
        assert!(matches!(
            next_message(&mut receiver),
            (ServerHeader::Value(ID, TYPE_ID, 6), payload) if payload == b"server"
        ));

        // The client has not yet seen "server", so its concurrent write must lose:
        // the client applies "server" when it arrives, and both peers converge.
        value.update_value(TYPE_ID, true, b("client")).unwrap();
        assert_eq!(value.get(), b("server"));
        assert!(
            signals.try_claim(None).is_none(),
            "an ignored client write must not signal callbacks"
        );

        value.acknowledge();
        value.update_value(TYPE_ID, true, b("client")).unwrap();
        assert_eq!(value.get(), b("client"));
        assert_eq!(
            signals.try_claim(None),
            Some((ID, b("client"), Some(b("server"))))
        );
    }

    #[test]
    fn every_unacknowledged_send_needs_its_own_acknowledgement() {
        let (value, _signals, mut receiver) = synced_value();
        value.set(b("first"), false).unwrap();
        value.set(b("second"), false).unwrap();
        next_message(&mut receiver);
        next_message(&mut receiver);

        value.acknowledge();
        value.update_value(TYPE_ID, false, b("client")).unwrap();
        assert_eq!(value.get(), b("second"), "one send is still in flight");

        value.acknowledge();
        value.update_value(TYPE_ID, false, b("client")).unwrap();
        assert_eq!(value.get(), b("client"));

        // Surplus acknowledgements must not make the counter wrap.
        value.acknowledge();
        value.update_value(TYPE_ID, false, b("again")).unwrap();
        assert_eq!(value.get(), b("again"));
    }

    #[test]
    fn reset_discards_every_unacknowledged_send() {
        let (value, _signals, mut receiver) = synced_value();
        value.set(b("first"), false).unwrap();
        value.set(b("second"), false).unwrap();
        next_message(&mut receiver);
        next_message(&mut receiver);

        value.reset();
        value.update_value(TYPE_ID, false, b("client")).unwrap();
        assert_eq!(value.get(), b("client"));
    }

    #[test]
    fn connection_sync_is_pending_until_acknowledged() {
        let (value, _signals, mut receiver) = value(true);
        value.sync().unwrap();
        assert!(matches!(
            next_message(&mut receiver),
            (ServerHeader::Value(ID, TYPE_ID, 7), payload) if payload == b"initial"
        ));

        value.update_value(TYPE_ID, false, b("client")).unwrap();
        assert_eq!(value.get(), b("initial"));
        value.acknowledge();
        value.update_value(TYPE_ID, false, b("client")).unwrap();
        assert_eq!(value.get(), b("client"));
    }

    /// The connection counts as connected before its states are synced. A
    /// set made in between must not be sent besides the sync: two messages
    /// for one counted send would let a change from the client through
    /// while the second is still on its way.
    #[test]
    fn a_set_before_the_sync_of_a_connection_is_sent_by_the_sync() {
        let (value, signals, mut receiver) = value(true);
        value.set(b("early"), true).unwrap();
        assert!(receiver.try_recv().is_err(), "the sync sends the value");
        assert_eq!(value.get(), b("early"));
        assert_eq!(
            signals.try_claim(None),
            Some((ID, b("early"), Some(b("initial"))))
        );

        value.sync().unwrap();
        assert!(matches!(
            next_message(&mut receiver),
            (ServerHeader::Value(ID, TYPE_ID, 5), payload) if payload == b"early"
        ));
        assert!(receiver.try_recv().is_err());

        // One message is on its way, and one acknowledgement answers it.
        value.update_value(TYPE_ID, false, b("client")).unwrap();
        assert_eq!(value.get(), b("early"));
        value.acknowledge();
        value.update_value(TYPE_ID, false, b("client")).unwrap();
        assert_eq!(value.get(), b("client"));
    }

    /// A set after the sync is sent and counted on top of it.
    #[test]
    fn a_set_after_the_sync_is_counted_besides_it() {
        let (value, _signals, mut receiver) = value(true);
        value.sync().unwrap();
        value.set(b("late"), false).unwrap();
        next_message(&mut receiver);
        assert!(matches!(
            next_message(&mut receiver),
            (ServerHeader::Value(ID, TYPE_ID, 4), payload) if payload == b"late"
        ));

        value.acknowledge();
        value.update_value(TYPE_ID, false, b("client")).unwrap();
        assert_eq!(value.get(), b("late"), "the set is still in flight");
        value.acknowledge();
        value.update_value(TYPE_ID, false, b("client")).unwrap();
        assert_eq!(value.get(), b("client"));
    }

    /// A disconnect ends the sync of its connection: the next one starts
    /// with a sync again, also when the reset is all that tells them apart.
    #[test]
    fn a_reset_makes_the_next_connection_sync_again() {
        let (value, _signals, mut receiver) = synced_value();
        value.reset();
        value.set(b("between"), false).unwrap();
        assert!(receiver.try_recv().is_err());

        value.sync().unwrap();
        assert!(matches!(
            next_message(&mut receiver),
            (ServerHeader::Value(ID, TYPE_ID, 7), payload) if payload == b"between"
        ));
        value.acknowledge();
        value.update_value(TYPE_ID, false, b("client")).unwrap();
        assert_eq!(value.get(), b("client"));
    }

    #[test]
    fn disconnected_server_writes_are_stored_without_sending_or_blocking_clients() {
        let (value, _signals, mut receiver) = value(false);
        value.set(b("offline"), false).unwrap();
        assert!(receiver.try_recv().is_err());
        value.update_value(TYPE_ID, false, b("client")).unwrap();
        assert_eq!(value.get(), b("client"));
    }

    #[test]
    fn mismatched_client_type_is_rejected_without_changing_the_value() {
        let (value, signals, _receiver) = value(true);
        let error = value
            .update_value(TYPE_ID + 1, true, b("client"))
            .unwrap_err();
        assert!(error.contains("root.value"), "{error}");
        assert_eq!(value.get(), b("initial"));
        assert!(signals.try_claim(None).is_none());
    }

    fn value_take(connected: bool) -> (Arc<ValueTakeCore>, MessageReceiver) {
        let (sender, receiver) = MessageSender::new();
        let value = ValueTakeCore::new(
            "root.take".into(),
            41,
            TYPE_ID,
            sender,
            Arc::new(AtomicBool::new(connected)),
        );
        (value, receiver)
    }

    #[test]
    fn oversized_value_take_is_rejected() {
        let (value, mut receiver) = value_take(true);
        value.sync().unwrap();
        let error = value
            .set(Bytes::from(vec![0; VALUE_MAX_SIZE + 1]), false)
            .unwrap_err();
        assert!(error.contains("root.take"), "{error}");
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn disconnected_blocking_value_take_returns_without_sending() {
        let (value, mut receiver) = value_take(false);
        // A regression would block forever, so bound it from another thread.
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = value.set(b("payload"), true);
            let _ = done.send(result);
        });
        let result = finished
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("blocking ValueTake::set waited without a client");
        assert!(result.is_ok());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn disconnected_static_is_sent_by_the_next_sync() {
        let (sender, mut receiver) = MessageSender::new();
        let connected = Arc::new(AtomicBool::new(false));
        let value = ValueStaticCore::new(
            "root.static".into(),
            42,
            TYPE_ID,
            b("initial"),
            sender,
            connected.clone(),
        );
        value.set(b("latest")).unwrap();
        assert!(receiver.try_recv().is_err());

        connected.store(true, Ordering::Release);
        value.sync().unwrap();
        assert!(matches!(
            next_message(&mut receiver),
            (ServerHeader::Static(42, TYPE_ID, 6), payload) if payload == b"latest"
        ));
    }

    /// The synchronization of a value is the builder's output, which is the
    /// value's message as `set` sends it.
    #[test]
    fn a_value_synchronization_queues_the_builder_output() {
        let (value, _, mut receiver) = value(true);
        let expected = ServerHeader::serialize_value::<32>(ID, TYPE_ID, b"initial").unwrap();
        let expected = vec![(SenderData::from(expected).to_vec(), false)];
        assert_eq!(
            plain(&value.sync_messages(&b("initial")).unwrap()),
            expected
        );
        value.sync().unwrap();
        assert_eq!(receiver.drain(), expected);
    }

    #[test]
    fn a_static_synchronization_queues_the_builder_output() {
        let (sender, mut receiver) = MessageSender::new();
        let value = ValueStaticCore::new(
            "root.static".into(),
            ID,
            TYPE_ID,
            b("stored"),
            sender,
            Arc::new(AtomicBool::new(true)),
        );
        let expected = ServerHeader::serialize_static::<32>(ID, TYPE_ID, b"stored").unwrap();
        let expected = vec![(SenderData::from(expected).to_vec(), false)];
        assert_eq!(plain(&value.sync_messages(&b("stored")).unwrap()), expected);
        value.sync().unwrap();
        assert_eq!(receiver.drain(), expected);
    }
}
