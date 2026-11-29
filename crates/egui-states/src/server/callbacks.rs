use std::collections::HashMap;
use std::panic::Location;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};

use bytes::Bytes;
use parking_lot::Mutex;

use crate::server_core::signals::SignalsManager as CoreSignalsManager;
use crate::typed::ObjectType;

use super::argument_text::argument_text;
use super::state_server::ServerInner;
use super::{Result, ServerError};

/// What a server callback may return: nothing, or a [`Result`] whose error
/// the server logs with the state the callback is connected to.
///
/// A callback that only reacts returns nothing. One that calls the server's
/// fallible methods returns their result, or uses `?`:
///
/// ```no_run
/// # use egui_states::server::{StateServer, Value};
/// # fn main() -> egui_states::server::Result<()> {
/// # let server = StateServer::new()?;
/// # let count = Value::new(&server, "root.count", 0_u32, false)?;
/// # let double = Value::new(&server, "root.double", 0_u32, false)?;
/// # let (a, b) = (double.clone(), double.clone());
/// let _printed = count.connect(|count| println!("count: {count}"));
/// let _doubled = count.connect(move |count| a.set(count * 2));
/// let _checked = count.connect(move |count| {
///     b.set(count.checked_mul(2).ok_or("count is too large")?)?;
///     Ok(())
/// });
/// # Ok(())
/// # }
/// ```
///
/// Only these two types implement it, so a callback using `?` needs no
/// annotation of its error type. A closure whose whole body diverges, such as
/// `panic!` or `todo!`, therefore needs `-> ()`.
///
/// An error the callback returns, or a panic, is logged as an error through
/// the `log` crate, target `egui_states`. The message names the state, where
/// the callback was connected and the value it received, followed by the
/// error or the panic message:
///
/// ```text
/// Callback error in Value root.sample.info: callback at src/callbacks.rs:118:32 failed for SampleInfo { mebibytes: 3, note: "generated" }: value is too large
/// Callback error in Value root.values.count: callback at src/callbacks.rs:131:32 panicked for (3, 2): index out of bounds
/// ```
///
/// The value is read from the received bytes with the state's type
/// description, so state types need no `Debug`, and shortened: strings to 40
/// characters, lists to 6 items, maps to 4 entries, nesting to 2 levels and
/// the whole value to 100 characters. A callback of
/// [`connect_previous`](super::Value::connect_previous) shows the value and
/// the previous one as a pair. No value is shown for a callback that receives
/// none, such as one of a `Signal<()>` or `on_disconnect`, or a transfer
/// handle.
pub trait CallbackResult: sealed::Sealed {
    /// The error of the callback, if it returned one.
    #[doc(hidden)]
    fn into_result(self) -> Result<()>;
}

impl CallbackResult for () {
    fn into_result(self) -> Result<()> {
        Ok(())
    }
}

impl CallbackResult for Result<()> {
    fn into_result(self) -> Result<()> {
        self
    }
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for () {}
    impl Sealed for super::Result<()> {}

    pub trait SealedAnswer<Resp> {}
    impl<Resp> SealedAnswer<Resp> for Resp {}
    impl<Resp> SealedAnswer<Resp> for super::Result<Resp> {}
}

/// What a request handler may return: the answer, or a [`Result`] whose
/// error rejects the request.
///
/// The error's [message](super::ServerError::message) reaches the client as
/// the reason of `RequestError::Rejected`, and the server does not log it:
/// every `Err` is a rejection, also one that `?` passes on from a failing
/// server call. A panic is the handler's bug: the client receives
/// `RequestError::Handler`, and the panic is logged.
///
/// ```no_run
/// # use egui_states::server::{Request, StateServer};
/// # fn main() -> egui_states::server::Result<()> {
/// # let server = StateServer::new()?;
/// let double = Request::<u32, u32>::new(&server, "root.double")?;
/// let _plain = double.on_request(|n| n * 2);
/// let _checked = double.on_request(|n| {
///     let doubled = n.checked_mul(2).ok_or("the number is too large")?;
///     Ok(doubled)
/// });
/// # Ok(())
/// # }
/// ```
///
/// Only these two forms implement it, and neither needs a type annotation:
/// `Ok(x)` and `Err("reason".into())` infer the error type.
pub trait HandlerResult<Resp>: sealed::SealedAnswer<Resp> {
    /// The answer, or the reason for rejecting the request.
    #[doc(hidden)]
    fn into_answer(self) -> Result<Resp>;
}

impl<Resp> HandlerResult<Resp> for Resp {
    fn into_answer(self) -> Result<Resp> {
        Ok(self)
    }
}

impl<Resp> HandlerResult<Resp> for Result<Resp> {
    fn into_answer(self) -> Result<Resp> {
        self
    }
}

/// Why a callback did not complete.
pub(super) enum CallbackFailure {
    /// The value it was to receive could not be decoded.
    Decode(ServerError),
    /// It returned an error.
    Returned(ServerError),
}

/// What a callback receives of the event of its state.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Argument {
    /// Nothing of the state's value, such as a transfer handle or nothing at
    /// all.
    None,
    /// The value.
    Value,
    /// The value and the value it replaced.
    Pair,
}

/// How a state describes its value, to show it in the message of a failure.
/// Building the description may be costly, so it is built only then.
pub(super) type Describe = fn() -> ObjectType;

/// What a state is, for the messages of its callbacks' failures.
#[derive(Clone)]
pub(super) struct StateName {
    /// Kind and path of the state, such as `Value root.values.title`.
    pub(super) label: Arc<str>,
    /// How the state describes the value its callbacks receive, if they
    /// receive one.
    pub(super) describe: Option<Describe>,
}

pub(super) type Callback = Arc<
    dyn Fn(Bytes, Option<Bytes>) -> std::result::Result<(), CallbackFailure>
        + Send
        + Sync
        + 'static,
>;

#[derive(Clone)]
pub(super) struct CallbackEntry {
    pub(super) id: u64,
    pub(super) callback: Callback,
    /// What the state is, for the message of a failure.
    pub(super) state: StateName,
    /// Where the application connected the callback.
    pub(super) location: &'static Location<'static>,
    /// What the callback receives.
    pub(super) argument: Argument,
    /// Whether this callback needs the replaced value. Registration passes the
    /// aggregate over all entries for a value, so the previous value is only kept
    /// while at least one callback asks for it.
    pub(super) wants_previous: bool,
}

impl CallbackEntry {
    /// The text of what the callback received from `data` and `previous`,
    /// for the message of its failure. `None` if it received no value, its
    /// value is `()`, or the bytes do not match the state's description.
    pub(super) fn argument_text(&self, data: &[u8], previous: Option<&[u8]>) -> Option<String> {
        if self.argument == Argument::None {
            return None;
        }
        let object_type = (self.state.describe?)();
        if object_type == ObjectType::Empty {
            return None;
        }
        match self.argument {
            Argument::None => None,
            Argument::Value => argument_text(&object_type, data),
            Argument::Pair => {
                let value = argument_text(&object_type, data)?;
                let previous = argument_text(&object_type, previous?)?;
                Some(format!("({value}, {previous})"))
            }
        }
    }
}

/// Callbacks per value. A value's entries are shared with the workers that
/// run them, so an event takes a reference instead of copying the list;
/// registration, which is rare, replaces the list.
pub(super) struct CallbackRegistry {
    next_id: AtomicU64,
    callbacks: Mutex<HashMap<u64, Arc<[CallbackEntry]>>>,
}

impl CallbackRegistry {
    pub(super) fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            callbacks: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn add(
        &self,
        signals: &CoreSignalsManager,
        value_id: u64,
        callback: Callback,
        state: StateName,
        location: &'static Location<'static>,
        argument: Argument,
    ) -> u64 {
        let wants_previous = argument == Argument::Pair;
        let callback_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut callbacks = self.callbacks.lock();
        let mut entries = callbacks
            .get(&value_id)
            .map_or_else(Vec::new, |entries| entries.to_vec());
        entries.push(CallbackEntry {
            id: callback_id,
            callback,
            state,
            location,
            argument,
            wants_previous,
        });
        signals.set_register(value_id, true, any_wants_previous(&entries));
        callbacks.insert(value_id, entries.into());
        callback_id
    }

    pub(super) fn remove(&self, signals: &CoreSignalsManager, value_id: u64, callback_id: u64) {
        let mut callbacks = self.callbacks.lock();
        if let Some(entries) = callbacks.get(&value_id) {
            let entries: Vec<CallbackEntry> = entries
                .iter()
                .filter(|entry| entry.id != callback_id)
                .cloned()
                .collect();
            if entries.is_empty() {
                callbacks.remove(&value_id);
                signals.set_register(value_id, false, false);
            } else {
                // Dropping the last previous-value callback stops the previous value
                // from being carried, so the flag has to be recomputed here too.
                signals.set_register(value_id, true, any_wants_previous(&entries));
                callbacks.insert(value_id, entries.into());
            }
        }
    }

    /// Drops every callback and unregisters its value, which also discards the
    /// value's pending changes.
    ///
    /// Used at teardown: states can outlive the server and share its signals,
    /// so a value left registered would keep queueing changes nobody drains.
    /// Handles still alive cannot do this themselves, because their server is
    /// gone.
    pub(super) fn clear(&self, signals: &CoreSignalsManager) {
        let callbacks = std::mem::take(&mut *self.callbacks.lock());
        for value_id in callbacks.keys() {
            signals.set_register(*value_id, false, false);
        }
    }

    pub(super) fn get(&self, value_id: u64) -> Arc<[CallbackEntry]> {
        self.callbacks
            .lock()
            .get(&value_id)
            .cloned()
            .unwrap_or_else(|| Arc::new([]))
    }
}

fn any_wants_previous(entries: &[CallbackEntry]) -> bool {
    entries.iter().any(|entry| entry.wants_previous)
}

#[must_use = "the callback is disconnected when its handle is dropped"]
/// Owning handle for a registered server callback.
///
/// Dropping or explicitly disconnecting the handle unregisters the callback.
/// Keep it alive for as long as the callback should remain connected.
///
/// The handle does not keep the server alive. A callback connected after its
/// server was dropped is discarded, and its handle does nothing.
pub struct CallbackHandle {
    pub(super) server: Weak<ServerInner>,
    pub(super) value_id: u64,
    pub(super) callback_id: u64,
    /// Runs once when the callback is disconnected.
    pub(super) cleanup: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl CallbackHandle {
    /// A handle for a callback that was never registered because its server
    /// had already been dropped. Disconnecting it does nothing.
    pub(super) fn detached(value_id: u64) -> Self {
        Self {
            server: Weak::new(),
            value_id,
            callback_id: 0,
            cleanup: parking_lot::Mutex::new(None),
        }
    }

    /// Runs `cleanup` when the callback is disconnected.
    pub(super) fn on_disconnect(self, cleanup: impl FnOnce() + Send + 'static) -> Self {
        *self.cleanup.lock() = Some(Box::new(cleanup));
        self
    }

    /// Disconnects the callback.
    ///
    /// Calling this more than once is harmless.
    pub fn disconnect(&self) {
        if let Some(server) = self.server.upgrade() {
            server
                .callbacks
                .remove(&server.signals, self.value_id, self.callback_id);
        }
        if let Some(cleanup) = self.cleanup.lock().take() {
            cleanup();
        }
    }
}

impl Drop for CallbackHandle {
    fn drop(&mut self) {
        self.disconnect();
    }
}
