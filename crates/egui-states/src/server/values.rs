//! Server handles for synchronized scalar values and events.

use std::marker::PhantomData;
use std::panic::Location;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::Typed;
use crate::server_core::states::value::{SignalCore, ValueCore, ValueStaticCore, ValueTakeCore};

use super::callbacks::{CallbackHandle, CallbackResult};
use super::state_server::{StateServer, WeakServer, deserialize_bytes, serialize_bytes};
use super::{Result, ServerError};

#[derive(Clone)]
/// Server-side handle for a bidirectional synchronized value.
///
/// The server wins concurrent writes. Each [`Self::set`] stays pending until
/// the client acknowledges it, and a client write that arrives in the meantime
/// is discarded without running callbacks; the client then takes the server's
/// value. A value set continuously therefore cannot be changed reliably from
/// the client.
pub struct Value<T> {
    server: WeakServer,
    id: u64,
    pub(crate) inner: Arc<ValueCore>,
    _type: PhantomData<T>,
}

impl<T> Value<T>
where
    T: Serialize + Typed,
{
    /// Registers `name` with `initial_value` and callback queueing mode.
    ///
    /// Set `queue` to `true` to preserve every signaled client change; in
    /// single mode pending changes may coalesce to the latest value.
    pub fn new(
        server: &StateServer,
        name: impl Into<String>,
        initial_value: T,
        queue: bool,
    ) -> Result<Self> {
        let (id, inner) = server.add_value(name.into(), initial_value, queue)?;
        Ok(Self {
            server: server.downgrade(),
            id,
            inner,
            _type: PhantomData,
        })
    }
}

impl<T> Value<T>
where
    T: Serialize,
{
    /// Replaces the value without emitting callbacks.
    pub fn set(&self, value: T) -> Result<()> {
        self.set_with_signal(value, false)
    }

    /// Replaces the value and emits callbacks.
    pub fn set_signal(&self, value: T) -> Result<()> {
        self.set_with_signal(value, true)
    }

    /// Replaces the value, emitting callbacks when `set_signal` is true.
    fn set_with_signal(&self, value: T, set_signal: bool) -> Result<()> {
        let data = serialize_bytes(&value)?;
        self.inner.set(data, set_signal).map_err(ServerError::new)
    }
}

impl<T> Value<T> {
    /// Switches callback delivery to queue mode: every change is kept and
    /// delivered in order.
    ///
    /// The state definition sets the starting mode (`#[state(queue)]`); this
    /// overrides it until the next switch. Changes already pending are kept.
    pub fn signal_set_to_queue(&self) {
        self.server.set_signal_to_queue(self.id);
    }

    /// Switches callback delivery to single mode: pending changes coalesce to
    /// the latest one.
    ///
    /// The state definition sets the starting mode (`#[state(queue)]`); this
    /// overrides it until the next switch. Of the changes already queued, only
    /// the newest is delivered.
    pub fn signal_set_to_single(&self) {
        self.server.set_signal_to_single(self.id);
    }
}

impl<T> Value<T>
where
    T: for<'a> Deserialize<'a> + Send + 'static,
{
    /// Returns the server's current value.
    pub fn get(&self) -> Result<T> {
        deserialize_bytes(&self.inner.get())
    }

    /// Registers a callback for signaled changes from either peer.
    ///
    /// Retain the returned handle to keep the callback connected.
    ///
    /// The callback may return nothing or a [`Result`]; the server logs an
    /// error it returns or a panic with the value it received, see
    /// [`CallbackResult`].
    #[track_caller]
    pub fn connect<R: CallbackResult>(
        &self,
        callback: impl Fn(T) -> R + Send + Sync + 'static,
    ) -> CallbackHandle {
        self.server
            .add_typed_callback(self.id, Location::caller(), callback)
    }

    /// Connects a callback that also receives the value being replaced.
    ///
    /// The previous value is the one the callback was last notified about, not
    /// necessarily the immediate predecessor: in single mode successive changes
    /// coalesce, so `a -> b -> c` delivering only `c` reports `(c, a)`.
    #[track_caller]
    pub fn connect_previous<R: CallbackResult>(
        &self,
        callback: impl Fn(T, T) -> R + Send + Sync + 'static,
    ) -> CallbackHandle {
        self.server
            .add_typed_callback_previous(self.id, Location::caller(), callback)
    }
}

#[derive(Clone)]
/// Server-controlled value that is read-only on the client.
pub struct Static<T> {
    inner: Arc<ValueStaticCore>,
    _type: PhantomData<T>,
}

impl<T> Static<T>
where
    T: Serialize + Typed,
{
    /// Registers `name` with `initial_value`.
    pub fn new(server: &StateServer, name: impl Into<String>, initial_value: T) -> Result<Self> {
        let (_, inner) = server.add_static(name.into(), initial_value)?;
        Ok(Self {
            inner,
            _type: PhantomData,
        })
    }
}

impl<T> Static<T>
where
    T: Serialize,
{
    /// Replaces the value.
    pub fn set(&self, value: T) -> Result<()> {
        let data = serialize_bytes(&value)?;
        self.inner.set(data).map_err(ServerError::new)
    }
}

impl<T> Static<T>
where
    T: for<'a> Deserialize<'a>,
{
    /// Returns the server's current value.
    pub fn get(&self) -> Result<T> {
        deserialize_bytes(&self.inner.get())
    }
}

#[derive(Clone)]
/// One-shot value sent by the server and consumed by the client.
pub struct ValueTake<T> {
    inner: Arc<ValueTakeCore>,
    _type: PhantomData<T>,
}

impl<T> ValueTake<T>
where
    T: Typed,
{
    /// Registers a one-shot value under `name`.
    pub fn new(server: &StateServer, name: impl Into<String>) -> Result<Self> {
        let (_, inner) = server.add_value_take::<T>(name.into())?;
        Ok(Self {
            inner,
            _type: PhantomData,
        })
    }
}

impl<T> ValueTake<T>
where
    T: Serialize,
{
    /// Sends a value to the client.
    ///
    /// With `blocking`, a subsequent send waits for the active client to
    /// take this value or disconnect. Viewers receive values on a best-effort
    /// basis and can miss sends before their first sync of this state.
    pub fn set(&self, value: T, blocking: bool) -> Result<()> {
        let data = serialize_bytes(&value)?;
        self.inner.set(data, blocking).map_err(ServerError::new)
    }
}

#[derive(Clone)]
/// Event that does not retain a value.
///
/// Client emissions arrive at callbacks registered with [`Self::connect`]. On
/// the server, [`Self::emit`] emits directly to those local callbacks; it does
/// not send an event to the client.
pub struct Signal<T> {
    server: WeakServer,
    id: u64,
    inner: Arc<SignalCore>,
    _type: PhantomData<T>,
}

impl<T> Signal<T>
where
    T: Typed,
{
    /// Registers an event and chooses queue or coalescing single mode.
    pub fn new(server: &StateServer, name: impl Into<String>, queue: bool) -> Result<Self> {
        let (id, inner) = server.add_signal::<T>(name.into(), queue)?;
        Ok(Self {
            server: server.downgrade(),
            id,
            inner,
            _type: PhantomData,
        })
    }
}

impl<T> Signal<T>
where
    T: Serialize,
{
    /// Emits an event from the server to local callbacks, as if the client
    /// had emitted it.
    ///
    /// This does not send the event to the client.
    pub fn emit(&self, value: T) -> Result<()> {
        let data = serialize_bytes(&value)?;
        self.inner.set(data);
        Ok(())
    }
}

impl<T> Signal<T> {
    /// Switches callback delivery to queue mode: every change is kept and
    /// delivered in order.
    ///
    /// The state definition sets the starting mode (`#[state(queue)]`); this
    /// overrides it until the next switch. Changes already pending are kept.
    pub fn signal_set_to_queue(&self) {
        self.server.set_signal_to_queue(self.id);
    }

    /// Switches callback delivery to single mode: pending changes coalesce to
    /// the latest one.
    ///
    /// The state definition sets the starting mode (`#[state(queue)]`); this
    /// overrides it until the next switch. Of the changes already queued, only
    /// the newest is delivered.
    pub fn signal_set_to_single(&self) {
        self.server.set_signal_to_single(self.id);
    }
}

impl<T> Signal<T>
where
    T: for<'a> Deserialize<'a> + Send + 'static,
{
    /// Registers a value-taking callback and returns its owning handle.
    ///
    /// Retain the returned handle to keep the callback connected. A callback
    /// of a `Signal<()>` takes the unit value: `signal.connect(|()| ...)`.
    ///
    /// The callback may return nothing or a [`Result`]; the server logs an
    /// error it returns or a panic with the value it received, see
    /// [`CallbackResult`].
    #[track_caller]
    pub fn connect<R: CallbackResult>(
        &self,
        callback: impl Fn(T) -> R + Send + Sync + 'static,
    ) -> CallbackHandle {
        self.server
            .add_typed_callback(self.id, Location::caller(), callback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::VALUE_MAX_SIZE;

    #[test]
    fn values_round_trip_without_a_client() {
        let server = StateServer::new().unwrap();
        let value = Value::new(&server, "root.value", String::from("initial"), false).unwrap();
        let static_value = Static::new(&server, "root.static", 10_i32).unwrap();

        assert_eq!(value.get().unwrap(), "initial");
        value.set(String::from("changed")).unwrap();
        assert_eq!(value.get().unwrap(), "changed");

        assert_eq!(static_value.get().unwrap(), 10);
        static_value.set(20).unwrap();
        assert_eq!(static_value.get().unwrap(), 20);
    }

    #[test]
    fn oversized_values_are_rejected_without_a_client() {
        let server = StateServer::new().unwrap();
        let value = Value::new(&server, "root.value", String::from("initial"), false).unwrap();
        let static_value = Static::new(&server, "root.static", String::from("initial")).unwrap();

        // no client is connected, but the value would be sent by sync() after a handshake
        let too_large = "a".repeat(VALUE_MAX_SIZE + 1);

        let error = value.set(too_large.clone()).unwrap_err();
        assert!(error.message().contains("root.value"), "{error}");
        assert_eq!(value.get().unwrap(), "initial");

        let error = static_value.set(too_large).unwrap_err();
        assert!(error.message().contains("root.static"), "{error}");
        assert_eq!(static_value.get().unwrap(), "initial");
    }

    #[test]
    fn oversized_initial_value_is_rejected() {
        let server = StateServer::new().unwrap();
        let too_large = "a".repeat(VALUE_MAX_SIZE + 1);

        assert!(Value::new(&server, "root.value", too_large.clone(), false).is_err());
        assert!(Static::new(&server, "root.static", too_large).is_err());
    }

    #[test]
    fn state_ids_are_unique_across_state_kinds() {
        let server = StateServer::new().unwrap();
        Value::new(&server, "root.duplicate", 1_i32, false).unwrap();

        assert!(Static::new(&server, "root.duplicate", 1_i32).is_err());
    }
}
