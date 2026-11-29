//! Server handle of a client-to-server request.

use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, Location, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::Typed;
use crate::protocol::request::RequestFailure;
use crate::server_core::signals::SignalsManager as CoreSignalsManager;
use crate::server_core::states::request::RequestCore;
use crate::typed::ObjectType;

use super::Result;
use super::argument_text::argument_text;
use super::callbacks::{CallbackFailure, CallbackHandle, HandlerResult};
use super::state_server::{StateServer, deserialize_bytes, panic_message, serialize_bytes};

type Handler<Req, Resp> = Arc<dyn Fn(Req) -> Result<Resp> + Send + Sync>;

/// The handler that answers the requests, if one is set.
struct Installed<Req, Resp> {
    /// Tells this handler from the one that replaced it.
    token: u64,
    location: &'static Location<'static>,
    handler: Handler<Req, Resp>,
}

struct HandlerSlot<Req, Resp> {
    current: Mutex<Option<Installed<Req, Resp>>>,
    next_token: AtomicU64,
}

/// A client-to-server request, answered by one handler.
///
/// The handler set with [`Self::on_request`] runs on a callback worker for
/// each request of the client, and what it returns is sent back as the
/// answer. Requests to one state run one at a time; different states and
/// other callbacks run in parallel up to the server's signal workers, so a
/// handler that waits holds its worker for as long as it waits. Without a
/// handler the client is answered with `RequestError::NoHandler` at once.
///
/// State changes the handler makes before it returns reach the client before
/// the answer, except for low-priority states, the later parts of an
/// `Image` update split with `max_lines` that does not wait, file transfer
/// data, changes made while a new connection is still being synchronized,
/// and work handed to another thread.
///
/// The client may stop waiting for a request. One whose handler has not
/// started is skipped; a running handler finishes, and its answer is thrown
/// away, as is the answer to a request of a connection that has ended.
///
/// The handler stays set until its [`CallbackHandle`] is dropped, also when
/// every `Request` handle is dropped first.
pub struct Request<Req, Resp = ()> {
    id: u64,
    core: Arc<RequestCore>,
    slot: Arc<HandlerSlot<Req, Resp>>,
    _type: PhantomData<fn(Req) -> Resp>,
}

impl<Req, Resp> Clone for Request<Req, Resp> {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            core: self.core.clone(),
            slot: self.slot.clone(),
            _type: PhantomData,
        }
    }
}

impl<Req, Resp> Request<Req, Resp>
where
    Req: for<'a> Deserialize<'a> + Typed + Send + 'static,
    Resp: Serialize + Typed + Send + 'static,
{
    /// Registers a request with the request type `Req` and the answer type
    /// `Resp`.
    #[track_caller]
    pub fn new(server: &StateServer, name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        let (id, core) = server.add_request::<Req, Resp>(name.clone())?;
        let slot = Arc::new(HandlerSlot {
            current: Mutex::new(None),
            next_token: AtomicU64::new(1),
        });
        let dispatch = Dispatch {
            label: format!("Request {name}"),
            core: core.clone(),
            slot: slot.clone(),
            signals: server.signals(),
            describe: Req::get_type,
        };
        // The dispatcher lives as long as the server, as the id stays
        // registered: a request waiting for a worker is never dropped
        // unanswered, and the handler keeps working without a `Request`
        // handle. It owns no `StateServer`; the user's handler, which may,
        // is dropped with the handle `on_request` returns.
        server.add_lasting_callback(id, Location::caller(), move |data, _| dispatch.run(&data));
        Ok(Self {
            id,
            core,
            slot,
            _type: PhantomData,
        })
    }
}

impl<Req, Resp> Request<Req, Resp>
where
    Req: Send + 'static,
    Resp: Send + 'static,
{
    /// Sets the handler that answers the client's requests, replacing an
    /// earlier one.
    ///
    /// The handler returns the answer, or a `Result` whose `Err` rejects the
    /// request: its message reaches the client as `RequestError::Rejected`
    /// and is not logged. A panic is a bug: the client receives
    /// `RequestError::Handler`, and the panic is logged. See
    /// [`HandlerResult`].
    ///
    /// A request that is already running finishes on the handler that
    /// started it. Retain the returned handle: dropping it removes the
    /// handler, if it is still the current one, and requests are then
    /// answered with `RequestError::NoHandler`. For a `Request<Req, ()>` the
    /// handler returns `()`.
    ///
    /// ```no_run
    /// # use egui_states::server::{Request, StateServer};
    /// # fn main() -> egui_states::server::Result<()> {
    /// # let server = StateServer::new()?;
    /// let list = Request::<String, Vec<String>>::new(&server, "root.list")?;
    /// let _handler = list.on_request(|folder| {
    ///     let entries = std::fs::read_dir(&folder).map_err(|e| e.to_string())?;
    ///     Ok(entries
    ///         .filter_map(|entry| entry.ok())
    ///         .map(|entry| entry.file_name().to_string_lossy().into_owned())
    ///         .collect())
    /// });
    /// # Ok(())
    /// # }
    /// ```
    #[track_caller]
    pub fn on_request<R: HandlerResult<Resp>>(
        &self,
        handler: impl Fn(Req) -> R + Send + Sync + 'static,
    ) -> CallbackHandle {
        let slot = self.slot.clone();
        let core = self.core.clone();
        let token = slot.next_token.fetch_add(1, Ordering::Relaxed);
        let installed = Installed {
            token,
            location: Location::caller(),
            handler: Arc::new(move |request| handler(request).into_answer()),
        };
        // The flag changes under the lock of the slot, so it always follows
        // the last change of the handler. The replaced handler is dropped
        // after the lock is released, as its drop may run any code.
        let replaced = {
            let mut current = slot.current.lock();
            let replaced = current.replace(installed);
            core.set_handler(true);
            replaced
        };
        drop(replaced);
        CallbackHandle::detached(self.id).on_disconnect(move || {
            let removed = {
                let mut current = slot.current.lock();
                if current
                    .as_ref()
                    .is_some_and(|installed| installed.token == token)
                {
                    core.set_handler(false);
                    current.take()
                } else {
                    None
                }
            };
            drop(removed);
        })
    }
}

/// Hands each request to the current handler and sends its answer.
struct Dispatch<Req, Resp> {
    label: String,
    core: Arc<RequestCore>,
    slot: Arc<HandlerSlot<Req, Resp>>,
    signals: CoreSignalsManager,
    describe: fn() -> ObjectType,
}

impl<Req, Resp> Dispatch<Req, Resp>
where
    Req: for<'a> Deserialize<'a>,
    Resp: Serialize,
{
    fn run(&self, data: &[u8]) -> std::result::Result<(), CallbackFailure> {
        if !self.core.begin() {
            return Ok(());
        }
        let current = self
            .slot
            .current
            .lock()
            .as_ref()
            .map(|installed| (installed.handler.clone(), installed.location));
        let Some((handler, location)) = current else {
            self.core.fail(RequestFailure::NoHandler, "");
            return Ok(());
        };
        let request = match deserialize_bytes::<Req>(data) {
            Ok(request) => request,
            Err(error) => {
                let message = format!("the request could not be decoded: {}", error.message());
                self.core.fail(RequestFailure::Protocol, &message);
                return Err(CallbackFailure::Decode(error));
            }
        };
        match catch_unwind(AssertUnwindSafe(|| handler(request))) {
            Ok(Ok(answer)) => {
                let sent = match serialize_bytes(&answer) {
                    Ok(answer) => self.core.answer(&answer),
                    Err(error) => {
                        let error = error.message().to_owned();
                        self.core.fail(
                            RequestFailure::Handler,
                            &format!("the answer could not be sent: {error}"),
                        );
                        Err(error)
                    }
                };
                // On an error the request is failed already.
                if let Err(error) = sent {
                    let message = format!("the answer could not be sent: {error}");
                    self.report(location, data, "failed", &message);
                }
            }
            Ok(Err(rejection)) => self
                .core
                .fail(RequestFailure::Rejected, rejection.message()),
            Err(payload) => {
                let message = panic_message(payload.as_ref()).to_owned();
                self.core.fail(RequestFailure::Handler, &message);
                self.report(location, data, "panicked", &message);
            }
        }
        Ok(())
    }

    /// Logs a failure of the handler, in the form of other callback
    /// failures.
    #[cold]
    fn report(&self, location: &Location, data: &[u8], what: &str, message: &str) {
        let argument = match (self.describe)() {
            ObjectType::Empty => None,
            object_type => argument_text(&object_type, data),
        };
        let argument = argument.map_or_else(String::new, |text| format!(" for {text}"));
        let text = format!(
            "Callback error in {}: handler at {location} {what}{argument}: {message}",
            self.label
        );
        if catch_unwind(AssertUnwindSafe(|| self.signals.error(&text))).is_err() {
            eprintln!("egui_states: {text}");
        }
    }
}

#[cfg(test)]
impl<Req, Resp> Request<Req, Resp> {
    fn has_handler(&self) -> bool {
        self.slot.current.lock().is_some()
    }
}

#[cfg(all(test, feature = "client"))]
impl<Req, Resp> Request<Req, Resp> {
    /// The id the client sends its requests to.
    pub(super) fn id(&self) -> u64 {
        self.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every form a handler may return compiles without annotations.
    #[test]
    fn handler_results_need_no_annotations() {
        let server = StateServer::new().unwrap();
        let number = Request::<String, u32>::new(&server, "root.number").unwrap();
        let unit = Request::<String>::new(&server, "root.unit").unwrap();
        let list = Request::<u8, Vec<String>>::new(&server, "root.list").unwrap();
        fn check(n: u32) -> Result<u32> {
            Ok(n)
        }

        let _handles = [
            number.on_request(|text| text.len() as u32),
            number.on_request(|text| Ok(text.len() as u32)),
            number.on_request(|text| {
                let parsed = text.parse::<u32>().ok().ok_or("not a number")?;
                Ok(parsed)
            }),
            number.on_request(|_| Err("no".into())),
            number.on_request(|_| {
                check(3)?;
                Ok(1)
            }),
            unit.on_request(|_| ()),
            unit.on_request(|_| Ok(())),
            unit.on_request(|_| {
                check(1)?;
                Ok(())
            }),
            list.on_request(|_| vec![]),
            list.on_request(|_| Ok(Vec::new())),
        ];
    }

    #[test]
    fn a_new_handler_replaces_the_old_one_and_its_handle_removes_only_itself() {
        let server = StateServer::new().unwrap();
        let request = Request::<u8, u8>::new(&server, "root.request").unwrap();
        assert!(!request.has_handler());

        let first = request.on_request(|n| n);
        assert!(request.has_handler());
        let second = request.clone().on_request(|n| n + 1);
        // The replaced handler's handle leaves the new one in place.
        drop(first);
        assert!(request.has_handler());
        second.disconnect();
        assert!(!request.has_handler());
    }

    #[test]
    fn a_request_name_is_unique_across_state_kinds() {
        let server = StateServer::new().unwrap();
        crate::server::Value::new(&server, "root.taken", 1_u8, false).unwrap();
        assert!(Request::<u8>::new(&server, "root.taken").is_err());
    }
}
