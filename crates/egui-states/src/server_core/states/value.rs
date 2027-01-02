use parking_lot::RwLock;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;

use crate::event::Event;
use crate::protocol::{ServerHeader, check_value_size};
use crate::server_core::net::sender::{MessageSender, SenderData};
use crate::server_core::server::{Acknowledge, SyncTrait};
use crate::server_core::signals::SignalsManager;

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
}

impl ValueCore {
    pub(crate) fn new(
        name: String,
        id: u64,
        type_id: u32,
        value: Bytes,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
        signals: SignalsManager,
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
        if w.pending == 0 {
            self.store(&mut w.value, value, signal);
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

        let prepared = self
            .connected
            .load(Ordering::Acquire)
            .then(|| ServerHeader::serialize_value(self.id, self.type_id, &value))
            .transpose()?;
        self.finish_set(value, set_signals, prepared)
    }

    fn finish_set(
        &self,
        value: Bytes,
        set_signals: bool,
        prepared: Option<SenderData>,
    ) -> Result<(), String> {
        let mut w = self.value.write();
        // The connection check before locking only saves serialization work.
        // If sync already sent the old value, this write needs its own send
        // and acknowledgement. Otherwise sync will carry this write.
        if w.synced && self.connected.load(Ordering::Acquire) {
            let message = match prepared {
                Some(message) => message,
                None => ServerHeader::serialize_value(self.id, self.type_id, &value)?,
            };
            w.pending += 1;
            // Sent before the value is stored, but under the same lock, so
            // the client and the signal consumers observe one order: message
            // first.
            self.sender.send(message);
        }
        self.store(&mut w.value, value, set_signals);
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

impl SyncTrait for ValueCore {
    fn sync(&self) -> Result<(), ()> {
        let mut w = self.value.write();
        let data =
            ServerHeader::serialize_value(self.id, self.type_id, &w.value).map_err(|_| ())?;
        // Set, not added: this is the only message of the connection so far,
        // whatever an earlier connection left behind.
        w.pending = 1;
        w.synced = true;
        // Sent under the lock, as `set` does: a set made meanwhile follows
        // this value on the wire instead of being overtaken by it.
        self.sender.send(data);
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
}

impl ValueTakeCore {
    pub(crate) fn new(
        name: String,
        id: u64,
        type_id: u32,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            id,
            type_id,
            event: Event::new(),
            lock: RwLock::new(()),
            sender,
            connected,
        })
    }

    pub(crate) fn set(&self, value: Bytes, blocking: bool) -> Result<(), String> {
        check_value_size(&self.name, value.len())?;

        if self.connected.load(Ordering::Acquire) {
            let message =
                ServerHeader::serialize_value_take(self.id, self.type_id, blocking, &value)?;

            let _guard = self.lock.write();

            match blocking {
                true => self.event.wait_clear(),
                false => self.event.wait(),
            }
            if !self.connected.load(Ordering::Acquire) {
                return Ok(());
            }

            self.sender.send(message);
        }
        Ok(())
    }
}

impl Acknowledge for ValueTakeCore {
    fn acknowledge(&self) {
        self.event.set();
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
}

impl ValueStaticCore {
    pub(crate) fn new(
        name: String,
        id: u64,
        type_id: u32,
        value: Bytes,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            id,
            type_id,
            value: RwLock::new(value),
            sender,
            connected,
        })
    }

    pub(crate) fn set(&self, value: Bytes) -> Result<(), String> {
        // checked even when disconnected, otherwise the value would be sent by sync()
        check_value_size(&self.name, value.len())?;

        let prepared = self
            .connected
            .load(Ordering::Acquire)
            .then(|| ServerHeader::serialize_static(self.id, self.type_id, &value))
            .transpose()?;
        self.finish_set(value, prepared)
    }

    fn finish_set(&self, value: Bytes, prepared: Option<SenderData>) -> Result<(), String> {
        let mut w = self.value.write();
        // A client may have connected and read the old value in sync()
        // while the setter was waiting for this lock.
        if self.connected.load(Ordering::Acquire) {
            let message = match prepared {
                Some(message) => message,
                None => ServerHeader::serialize_static(self.id, self.type_id, &value)?,
            };
            self.sender.send(message);
        }
        *w = value;
        Ok(())
    }

    #[inline]
    pub(crate) fn get(&self) -> Bytes {
        self.value.read().clone()
    }
}

impl SyncTrait for ValueStaticCore {
    fn sync(&self) -> Result<(), ()> {
        let w = self.value.read();
        let data = ServerHeader::serialize_static(self.id, self.type_id, &w).map_err(|_| ())?;
        // Sent under the lock; see `ValueCore::sync`.
        self.sender.send(data);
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
    use crate::server_core::net::sender::MessageReceiver;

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

    #[test]
    fn value_set_started_offline_is_sent_if_sync_wins_the_lock() {
        let (value, signals, mut receiver) = value(false);
        // The setter skipped serialization while disconnected. Before it can
        // lock the value, the new connection synchronizes the old contents.
        value.connected.store(true, Ordering::Release);
        value.sync().unwrap();
        value.finish_set(b("latest"), true, None).unwrap();

        assert_eq!(next_message(&mut receiver).1, b"initial");
        assert!(matches!(
            next_message(&mut receiver),
            (ServerHeader::Value(ID, TYPE_ID, 6), payload) if payload == b"latest"
        ));
        assert!(receiver.try_recv().is_err());
        assert_eq!(
            signals.try_claim(None),
            Some((ID, b("latest"), Some(b("initial"))))
        );

        value.acknowledge();
        value.update_value(TYPE_ID, false, b("client")).unwrap();
        assert_eq!(value.get(), b("latest"), "the set is still in flight");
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

    fn disconnected_static() -> (Arc<ValueStaticCore>, MessageReceiver) {
        let (sender, receiver) = MessageSender::new();
        let value = ValueStaticCore::new(
            "root.static".into(),
            42,
            TYPE_ID,
            b("initial"),
            sender,
            Arc::new(AtomicBool::new(false)),
        );
        (value, receiver)
    }

    #[test]
    fn disconnected_static_is_sent_by_the_next_sync() {
        let (value, mut receiver) = disconnected_static();
        value.set(b("latest")).unwrap();
        assert!(receiver.try_recv().is_err());

        value.connected.store(true, Ordering::Release);
        value.sync().unwrap();
        assert!(matches!(
            next_message(&mut receiver),
            (ServerHeader::Static(42, TYPE_ID, 6), payload) if payload == b"latest"
        ));
    }

    #[test]
    fn static_set_started_offline_is_sent_if_sync_wins_the_lock() {
        let (value, mut receiver) = disconnected_static();
        // As for Value, there was no connection to prepare a message for.
        value.connected.store(true, Ordering::Release);
        value.sync().unwrap();
        value.finish_set(b("latest"), None).unwrap();

        assert_eq!(next_message(&mut receiver).1, b"initial");
        assert!(matches!(
            next_message(&mut receiver),
            (ServerHeader::Static(42, TYPE_ID, 6), payload) if payload == b"latest"
        ));
        assert!(receiver.try_recv().is_err());
        assert_eq!(value.get(), b("latest"));
    }
}
