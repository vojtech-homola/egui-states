//! The client handle of a request: a value sent to the server, and the answer
//! of its handler.

use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::client::messages::{ChannelMessage, MessageSender};
use crate::protocol::request::RequestFailure;
use crate::protocol::{MessageData, check_value_size, deserialize, to_message};

/// Where a [`Request`] is, as returned by [`Request::status`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestStatus {
    /// Nothing to show: nothing was sent, or the result was taken, cleared or
    /// cancelled.
    Idle,
    /// The request was sent and its answer has not arrived.
    Pending,
    /// The answer is here; read it with [`Request::read`], [`Request::get`] or
    /// [`Request::take`].
    Done,
    /// The request ended without an answer.
    Failed(RequestError),
}

/// Why a [`Request`] ended without an answer.
///
/// The server sends the message of `Rejected`, `Handler` and `Protocol` with
/// at most 4096 bytes: a longer one is cut on a character boundary and ends
/// with `…`.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestError {
    /// [`Request::send`] was called without a connection.
    NotConnected,
    /// [`Request::send`] was called on a passive client, which cannot send
    /// requests.
    Passive,
    /// The request value is over the value size limit (1 MiB).
    TooLarge,
    /// The connection ended before the answer arrived.
    Disconnected,
    /// The server has no handler registered for the request.
    NoHandler,
    /// The handler refused the request on purpose; the text is its reason.
    Rejected(String),
    /// The handler raised or panicked, or its answer could not be sent.
    Handler(String),
    /// A message could not be decoded: the request on the server, or the
    /// answer on the client. The server also answers this way to a request
    /// it does not know, which happens when the client's layout differs and
    /// the server checks no version.
    Protocol(String),
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConnected => f.write_str("not connected to the server"),
            Self::Passive => f.write_str("a passive client cannot send requests"),
            Self::TooLarge => f.write_str("the request is over the value size limit"),
            Self::Disconnected => f.write_str("the connection ended before the answer"),
            Self::NoHandler => f.write_str("the server has no handler for the request"),
            Self::Rejected(reason) => write!(f, "the request was rejected: {reason}"),
            Self::Handler(message) => write!(f, "the request failed: {message}"),
            Self::Protocol(message) => write!(f, "a request message could not be read: {message}"),
        }
    }
}

impl std::error::Error for RequestError {}

const IDLE: u8 = 0;
const PENDING: u8 = 1;
const DONE: u8 = 2;
const FAILED: u8 = 3;

/// The answer and the number of the last accepted send.
struct Slot<Resp> {
    answer: Option<Resp>,
    number: u32,
}

/// What all clones of a request handle share.
struct Inner<Resp> {
    name: String,
    id: u64,
    req_type: u32,
    resp_type: u32,
    sender: MessageSender,
    /// Whether the client has a connection, kept by its connection task.
    connected: Arc<AtomicBool>,
    context: egui::Context,
    /// The status kind, read without a lock. Every change is made while the
    /// slot is locked, and stored after the error it reports.
    status: AtomicU8,
    slot: Mutex<Slot<Resp>>,
    /// The error of the `Failed` status, set before the status is stored and
    /// cleared after the status left `Failed`.
    error: Mutex<Option<RequestError>>,
    /// Pauses a send between its reads of the role and of the connection.
    #[cfg(test)]
    gap: crate::test_support::Pause,
}

impl<Resp> Inner<Resp> {
    fn kind(&self) -> u8 {
        self.status.load(Ordering::Acquire)
    }

    /// Ends the request in `Failed`. The slot must be locked.
    fn set_failed(&self, error: RequestError) {
        *self.error.lock() = Some(error);
        self.status.store(FAILED, Ordering::Release);
    }

    /// Moves to `kind`, which is not `Failed`. The slot must be locked.
    fn set_kind(&self, kind: u8) {
        let was = self.status.swap(kind, Ordering::AcqRel);
        if was == FAILED {
            *self.error.lock() = None;
        }
    }
}

/// A client-to-server request answered by one handler on the server.
///
/// [`Self::send`] sends a value and returns at once; the status then shows
/// whether the answer has arrived. One request is pending at a time: a send
/// while one is pending is refused. An accepted send drops what the previous
/// request left, an answer or an error.
///
/// ```no_run
/// # fn ui(ui: &mut egui::Ui, validate: &egui_states::Request<String, bool>) {
/// if ui.button("Check").clicked() {
///     validate.send("name");
/// }
/// match validate.status() {
///     egui_states::RequestStatus::Pending => {
///         ui.spinner();
///     }
///     egui_states::RequestStatus::Failed(error) => {
///         ui.label(error.to_string());
///     }
///     _ => {}
/// }
/// if let Some(valid) = validate.get() {
///     ui.label(if valid { "valid" } else { "invalid" });
/// }
/// # }
/// ```
///
/// Reading the status is one atomic load. A pending request fails with
/// [`RequestError::Disconnected`] when the connection ends, and a finished
/// result is kept; requests are never carried over to a new connection. Any
/// status change requests a repaint. Two widgets that use the same field see
/// each other's result.
pub struct Request<Req, Resp = ()> {
    inner: Arc<Inner<Resp>>,
    phantom: PhantomData<fn(Req)>,
}

impl<Req, Resp> Request<Req, Resp> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        name: String,
        id: u64,
        req_type: u32,
        resp_type: u32,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
        context: egui::Context,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                name,
                id,
                req_type,
                resp_type,
                sender,
                connected,
                context,
                status: AtomicU8::new(IDLE),
                slot: Mutex::new(Slot {
                    answer: None,
                    number: 0,
                }),
                error: Mutex::new(None),
                #[cfg(test)]
                gap: Default::default(),
            }),
            phantom: PhantomData,
        }
    }

    /// Returns where the request is.
    ///
    /// For `Idle`, `Pending` and `Done` this is one atomic load; `Failed`
    /// copies its error.
    pub fn status(&self) -> RequestStatus {
        loop {
            match self.inner.kind() {
                IDLE => return RequestStatus::Idle,
                PENDING => return RequestStatus::Pending,
                DONE => return RequestStatus::Done,
                _ => {
                    // A concurrent send or clear may have left `Failed` and
                    // removed the error since the load; then the next load
                    // shows where it went.
                    if let Some(error) = self.inner.error.lock().clone() {
                        return RequestStatus::Failed(error);
                    }
                }
            }
        }
    }

    /// Returns whether a request is pending, so [`Self::send`] would return
    /// `false`.
    pub fn is_busy(&self) -> bool {
        self.inner.kind() == PENDING
    }

    /// Returns whether a send would be accepted without dropping an untaken
    /// answer: nothing is pending and no answer waits. True in `Idle` and
    /// `Failed`.
    pub fn is_free(&self) -> bool {
        matches!(self.inner.kind(), IDLE | FAILED)
    }

    /// Looks at the answer without copying it; `None` unless the status is
    /// `Done`.
    ///
    /// The answer stays in place. Do not call this handle or a clone of it
    /// from `f`, other than to read its status: the answer is locked while
    /// `f` runs, so a nested `send`, `take`, `clear` or `cancel` waits for
    /// `f` forever.
    pub fn read<R>(&self, f: impl FnOnce(&Resp) -> R) -> Option<R> {
        if self.inner.kind() != DONE {
            return None;
        }
        let slot = self.inner.slot.lock();
        if self.inner.kind() != DONE {
            return None;
        }
        slot.answer.as_ref().map(f)
    }

    /// Returns a copy of the answer; `None` unless the status is `Done`.
    ///
    /// The answer stays in place.
    pub fn get(&self) -> Option<Resp>
    where
        Resp: Clone,
    {
        self.read(Resp::clone)
    }

    /// Moves the answer out, once, and returns to `Idle`; `None` unless the
    /// status is `Done`.
    ///
    /// An error is never taken: it stays until [`Self::clear`] or the next
    /// accepted [`Self::send`].
    pub fn take(&self) -> Option<Resp> {
        if self.inner.kind() != DONE {
            return None;
        }
        let answer = {
            let mut slot = self.inner.slot.lock();
            if self.inner.kind() != DONE {
                return None;
            }
            let answer = slot.answer.take();
            self.inner.set_kind(IDLE);
            answer
        };
        self.inner.context.request_repaint();
        answer
    }

    /// Stops waiting for a pending request and returns to `Idle`. Does
    /// nothing otherwise.
    ///
    /// The server skips the request if its handler has not started; a
    /// handler that is already running finishes, and its answer is thrown
    /// away. A new request can be sent at once.
    pub fn cancel(&self) {
        if self.inner.kind() != PENDING {
            return;
        }
        {
            let slot = self.inner.slot.lock();
            if self.inner.kind() != PENDING {
                return;
            }
            self.inner
                .sender
                .send(ChannelMessage::RequestCancel(self.inner.id, slot.number));
            self.inner.set_kind(IDLE);
        }
        self.inner.context.request_repaint();
    }

    /// Forgets a finished result, an answer or an error, and returns to
    /// `Idle`. Does nothing while a request is pending.
    pub fn clear(&self) {
        if !matches!(self.inner.kind(), DONE | FAILED) {
            return;
        }
        {
            let mut slot = self.inner.slot.lock();
            if !matches!(self.inner.kind(), DONE | FAILED) {
                return;
            }
            slot.answer = None;
            self.inner.set_kind(IDLE);
        }
        self.inner.context.request_repaint();
    }
}

impl<Req: Serialize, Resp> Request<Req, Resp> {
    /// Sends a request and returns at once.
    ///
    /// Returns `false` only when a request is already pending: then nothing
    /// is sent and nothing changes. Otherwise it returns `true`, and the
    /// status belongs to this send; a problem such as a missing connection
    /// shows as [`RequestStatus::Failed`]. A send before the server accepted
    /// the client, while it connects or waits for approval, fails with
    /// [`RequestError::NotConnected`]. On a passive client it fails with
    /// [`RequestError::Passive`].
    ///
    /// The `Into<Req>` parameter accepts values that convert to the request
    /// type, such as `&str` for a `Request<String, _>`.
    pub fn send<V: Into<Req>>(&self, value: V) -> bool {
        if self.inner.kind() == PENDING {
            return false;
        }
        // Encoded before the lock, unless the client is passive: then the
        // send fails without encoding. The role is checked again under the
        // lock, where it is ordered against the connection. The application's
        // conversion and serializer never run under the lock: they may use
        // this request themselves.
        let encode = |value: V| to_message(value.into());
        let mut value = Some(value);
        let mut data = match self.inner.sender.is_passive() {
            true => None,
            false => value.take().map(encode),
        };
        loop {
            {
                let mut slot = self.inner.slot.lock();
                if self.inner.kind() == PENDING {
                    return false;
                }
                // The connection first: the connection task publishes one
                // only after it recorded the role the server granted for it,
                // so a send that sees a connection reads that connection's
                // role. Read the other way round, an active role of an
                // earlier connection could pair with a passive one, which
                // drops the message.
                let connected = self.inner.connected.load(Ordering::SeqCst);
                #[cfg(test)]
                self.inner.gap.pause();
                let passive = self.inner.sender.is_passive();
                if passive || data.is_some() {
                    slot.answer = None;
                    slot.number = slot.number.wrapping_add(1);
                    match data.take() {
                        Some(data) if !passive => self.send_encoded(slot.number, data, connected),
                        _ => self.inner.set_failed(RequestError::Passive),
                    }
                    break;
                }
            }
            // Granted the active role since the first check: the payload is
            // encoded outside the lock, and everything is checked again.
            data = value.take().map(encode);
        }
        self.inner.context.request_repaint();
        true
    }
}

impl<Req, Resp> Request<Req, Resp> {
    /// Queues an encoded request `number`, or fails it; called under the
    /// slot lock.
    fn send_encoded(&self, number: u32, data: MessageData, connected: bool) {
        if let Err(error) = check_value_size(&self.inner.name, data.len()) {
            log::warn!(target: crate::LOG_TARGET, "{error}, the request was not sent");
            self.inner.set_failed(RequestError::TooLarge);
        } else if !connected {
            self.inner.set_failed(RequestError::NotConnected);
        } else {
            self.inner.sender.send(ChannelMessage::Request(
                self.inner.id,
                self.inner.req_type,
                number,
                data,
            ));
            self.inner.set_kind(PENDING);
        }
    }
}

impl<Req, Resp> Clone for Request<Req, Resp> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            phantom: PhantomData,
        }
    }
}

/// What the receive task does with a request state.
pub(crate) trait UpdateRequest: Sync + Send {
    /// Stores the answer to request `number`.
    fn answer(&self, type_id: u32, number: u32, data: &[u8]) -> Result<(), String>;
    /// Ends request `number` without an answer.
    fn fail(&self, number: u32, failure: RequestFailure, data: &[u8]) -> Result<(), String>;
    /// Fails a pending request, because the connection ended.
    fn disconnected(&self);
}

impl<Req, Resp> UpdateRequest for Request<Req, Resp>
where
    Resp: for<'a> Deserialize<'a> + Send + Sync,
{
    fn answer(&self, type_id: u32, number: u32, data: &[u8]) -> Result<(), String> {
        let mut slot = self.inner.slot.lock();
        // An answer to a cancelled or replaced request.
        if self.inner.kind() != PENDING || slot.number != number {
            return Ok(());
        }
        if type_id != self.inner.resp_type {
            let message = format!("Type id mismatch for Request: {}", self.inner.name);
            self.inner
                .set_failed(RequestError::Protocol(message.clone()));
            return Err(message);
        }
        match deserialize::<Resp>(data) {
            Ok(answer) => {
                slot.answer = Some(answer);
                self.inner.set_kind(DONE);
                Ok(())
            }
            Err(error) => {
                let message = format!("Parse error: {} for request: {}", error, self.inner.name);
                self.inner
                    .set_failed(RequestError::Protocol(message.clone()));
                Err(message)
            }
        }
    }

    fn fail(&self, number: u32, failure: RequestFailure, data: &[u8]) -> Result<(), String> {
        let slot = self.inner.slot.lock();
        if self.inner.kind() != PENDING || slot.number != number {
            return Ok(());
        }
        let message = match failure {
            RequestFailure::NoHandler => Ok(String::new()),
            _ => deserialize::<String>(data),
        };
        let (error, result) = match (failure, message) {
            (_, Err(error)) => {
                let message = format!(
                    "Parse error: {} for the failure of request: {}",
                    error, self.inner.name
                );
                (RequestError::Protocol(message.clone()), Err(message))
            }
            (RequestFailure::NoHandler, Ok(_)) => (RequestError::NoHandler, Ok(())),
            (RequestFailure::Rejected, Ok(reason)) => (RequestError::Rejected(reason), Ok(())),
            (RequestFailure::Handler, Ok(message)) => (RequestError::Handler(message), Ok(())),
            (RequestFailure::Protocol, Ok(message)) => (RequestError::Protocol(message), Ok(())),
        };
        self.inner.set_failed(error);
        drop(slot);
        result
    }

    fn disconnected(&self) {
        {
            let _slot = self.inner.slot.lock();
            if self.inner.kind() != PENDING {
                return;
            }
            self.inner.set_failed(RequestError::Disconnected);
        }
        self.inner.context.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{VALUE_MAX_SIZE, serialize};
    use tokio::sync::mpsc::UnboundedReceiver;

    type Receiver = UnboundedReceiver<Option<ChannelMessage>>;

    struct Fixture {
        request: Request<String, u32>,
        rx: Receiver,
        connected: Arc<AtomicBool>,
        context: egui::Context,
    }

    fn fixture() -> Fixture {
        let (sender, rx) = MessageSender::new();
        let connected = Arc::new(AtomicBool::new(true));
        let context = egui::Context::default();
        let request = Request::new(
            "root.request".into(),
            40,
            7,
            9,
            sender,
            connected.clone(),
            context.clone(),
        );
        Fixture {
            request,
            rx,
            connected,
            context,
        }
    }

    fn sent(rx: &mut Receiver) -> (u32, String) {
        match rx.try_recv() {
            Ok(Some(ChannelMessage::Request(40, 7, number, data))) => {
                (number, deserialize(data.as_slice()).unwrap())
            }
            _ => panic!("expected a request message"),
        }
    }

    fn answer(value: u32) -> Vec<u8> {
        serialize::<_, 16>(&value).unwrap().as_slice().to_vec()
    }

    fn message(text: &str) -> Vec<u8> {
        serialize::<_, 16>(&text).unwrap().as_slice().to_vec()
    }

    #[test]
    fn a_send_is_pending_until_its_answer_arrives() {
        let mut f = fixture();
        assert_eq!(f.request.status(), RequestStatus::Idle);
        assert!(f.request.is_free() && !f.request.is_busy());

        assert!(f.request.send("first"));
        assert_eq!(sent(&mut f.rx), (1, "first".into()));
        assert_eq!(f.request.status(), RequestStatus::Pending);
        assert!(f.request.is_busy() && !f.request.is_free());
        assert_eq!(f.request.get(), None);

        // A second send while pending is refused and sends nothing.
        assert!(!f.request.send("second"));
        assert!(f.rx.try_recv().is_err());

        f.request.answer(9, 1, &answer(5)).unwrap();
        assert_eq!(f.request.status(), RequestStatus::Done);
        assert!(!f.request.is_busy() && !f.request.is_free());
        assert_eq!(f.request.read(|v| v * 2), Some(10));
        assert_eq!(f.request.get(), Some(5));
        assert_eq!(f.request.take(), Some(5));
        assert_eq!(f.request.take(), None);
        assert_eq!(f.request.status(), RequestStatus::Idle);
    }

    #[test]
    fn an_accepted_send_drops_the_previous_result() {
        let mut f = fixture();
        f.request.send("a");
        sent(&mut f.rx);
        f.request.answer(9, 1, &answer(1)).unwrap();

        // An untaken answer is dropped by the next send.
        assert!(f.request.send("b"));
        assert_eq!(sent(&mut f.rx), (2, "b".into()));
        assert_eq!(f.request.get(), None);
        f.request
            .fail(2, RequestFailure::Rejected, &message("no"))
            .unwrap();
        assert_eq!(
            f.request.status(),
            RequestStatus::Failed(RequestError::Rejected("no".into()))
        );
        assert!(f.request.is_free());

        // An error is never taken, and the next send drops it.
        assert_eq!(f.request.take(), None);
        assert!(matches!(f.request.status(), RequestStatus::Failed(_)));
        assert!(f.request.send("c"));
        assert_eq!(f.request.status(), RequestStatus::Pending);
    }

    #[test]
    fn each_failure_kind_becomes_its_error() {
        let cases = [
            (
                RequestFailure::NoHandler,
                Vec::new(),
                RequestError::NoHandler,
            ),
            (
                RequestFailure::Rejected,
                message("reason"),
                RequestError::Rejected("reason".into()),
            ),
            (
                RequestFailure::Handler,
                message("ValueError: bad"),
                RequestError::Handler("ValueError: bad".into()),
            ),
            (
                RequestFailure::Protocol,
                message("bad bytes"),
                RequestError::Protocol("bad bytes".into()),
            ),
        ];
        for (failure, payload, error) in cases {
            let mut f = fixture();
            f.request.send("x");
            let (number, _) = sent(&mut f.rx);
            f.request.fail(number, failure, &payload).unwrap();
            assert_eq!(f.request.status(), RequestStatus::Failed(error));
        }
    }

    #[test]
    fn without_a_connection_or_over_the_limit_nothing_is_sent() {
        let mut f = fixture();
        f.connected.store(false, Ordering::SeqCst);
        assert!(f.request.send("x"));
        assert_eq!(
            f.request.status(),
            RequestStatus::Failed(RequestError::NotConnected)
        );
        assert!(f.rx.try_recv().is_err());

        f.connected.store(true, Ordering::SeqCst);
        assert!(f.request.send("x".repeat(VALUE_MAX_SIZE + 1)));
        assert_eq!(
            f.request.status(),
            RequestStatus::Failed(RequestError::TooLarge)
        );
        assert!(f.rx.try_recv().is_err());
    }

    #[test]
    fn a_late_answer_to_a_cancelled_request_is_ignored() {
        let mut f = fixture();
        f.request.send("old");
        sent(&mut f.rx);
        f.request.cancel();
        assert_eq!(f.request.status(), RequestStatus::Idle);
        assert!(matches!(
            f.rx.try_recv(),
            Ok(Some(ChannelMessage::RequestCancel(40, 1)))
        ));

        // A new request can be sent at once.
        assert!(f.request.send("new"));
        assert_eq!(sent(&mut f.rx), (2, "new".into()));
        f.request.answer(9, 1, &answer(1)).unwrap();
        f.request
            .fail(1, RequestFailure::Handler, &message("late"))
            .unwrap();
        assert_eq!(f.request.status(), RequestStatus::Pending);
        f.request.answer(9, 2, &answer(2)).unwrap();
        assert_eq!(f.request.take(), Some(2));

        // An answer while idle is ignored too.
        f.request.answer(9, 2, &answer(3)).unwrap();
        assert_eq!(f.request.status(), RequestStatus::Idle);
    }

    #[test]
    fn cancel_and_clear_do_nothing_in_the_wrong_status() {
        let mut f = fixture();
        f.request.cancel();
        f.request.clear();
        assert!(f.rx.try_recv().is_err());

        f.request.send("x");
        sent(&mut f.rx);
        // `clear` does nothing while pending.
        f.request.clear();
        assert_eq!(f.request.status(), RequestStatus::Pending);
        f.request.answer(9, 1, &answer(4)).unwrap();
        // `cancel` does nothing once the answer is here.
        f.request.cancel();
        assert!(f.rx.try_recv().is_err());
        assert_eq!(f.request.status(), RequestStatus::Done);
        f.request.clear();
        assert_eq!(f.request.status(), RequestStatus::Idle);
        assert_eq!(f.request.get(), None);

        f.request.send("y");
        sent(&mut f.rx);
        f.request.fail(2, RequestFailure::NoHandler, &[]).unwrap();
        f.request.clear();
        assert_eq!(f.request.status(), RequestStatus::Idle);
    }

    #[test]
    fn a_disconnect_fails_a_pending_request_and_keeps_a_result() {
        let mut f = fixture();
        f.request.disconnected();
        assert_eq!(f.request.status(), RequestStatus::Idle);

        f.request.send("x");
        sent(&mut f.rx);
        f.request.disconnected();
        assert_eq!(
            f.request.status(),
            RequestStatus::Failed(RequestError::Disconnected)
        );

        f.request.send("y");
        sent(&mut f.rx);
        f.request.answer(9, 2, &answer(8)).unwrap();
        f.request.disconnected();
        assert_eq!(f.request.get(), Some(8));
    }

    #[test]
    fn an_answer_that_cannot_be_read_is_a_protocol_error() {
        let mut f = fixture();
        f.request.send("x");
        sent(&mut f.rx);
        assert!(f.request.answer(3, 1, &answer(1)).is_err());
        assert!(matches!(
            f.request.status(),
            RequestStatus::Failed(RequestError::Protocol(_))
        ));

        f.request.send("y");
        sent(&mut f.rx);
        assert!(f.request.answer(9, 2, &[0xff; 6]).is_err());
        assert!(matches!(
            f.request.status(),
            RequestStatus::Failed(RequestError::Protocol(_))
        ));

        // A failure whose message cannot be read is one as well.
        f.request.send("z");
        sent(&mut f.rx);
        assert!(f.request.fail(3, RequestFailure::Handler, &[0xff]).is_err());
        assert!(matches!(
            f.request.status(),
            RequestStatus::Failed(RequestError::Protocol(_))
        ));
    }

    #[test]
    fn every_status_change_by_the_ui_requests_a_repaint() {
        let f = fixture();
        // Whether a repaint was requested since the last call; a frame
        // consumes the request.
        let repainted = || {
            let requested = f.context.has_requested_repaint();
            let mut output = f.context.run_ui(egui::RawInput::default(), |_| {});
            output.textures_delta.clear();
            requested
        };
        repainted();
        f.request.send("x");
        assert!(repainted());
        f.request.cancel();
        assert!(repainted());
        f.request.send("y");
        assert!(repainted());
        f.request.disconnected();
        assert!(repainted());
        f.request.clear();
        assert!(repainted());
        // egui may ask for a few frames of its own; let them pass.
        for _ in 0..10 {
            if !repainted() {
                break;
            }
        }
        // Nothing changes, so nothing is repainted.
        f.request.clear();
        f.request.cancel();
        assert!(f.request.take().is_none());
        assert!(!repainted());
    }

    #[test]
    fn a_unit_request_sends_an_empty_value() {
        let (sender, mut rx) = MessageSender::new();
        let request: Request<(), ()> = Request::new(
            "root.unit".into(),
            41,
            1,
            1,
            sender,
            Arc::new(AtomicBool::new(true)),
            egui::Context::default(),
        );
        assert!(request.send(()));
        match rx.try_recv() {
            Ok(Some(ChannelMessage::Request(41, 1, 1, data))) => {
                assert!(data.as_slice().is_empty())
            }
            _ => panic!("expected a request message"),
        }
        request.answer(1, 1, &[]).unwrap();
        assert_eq!(request.take(), Some(()));
    }

    /// A passive client sends no request: the send returns `true` and fails
    /// at once with `Passive`.
    #[test]
    fn a_passive_client_fails_a_request_without_sending_it() {
        let mut f = fixture();
        f.request
            .inner
            .sender
            .role()
            .grant(crate::protocol::Role::Passive);
        assert!(f.request.send("ask"));
        assert_eq!(
            f.request.status(),
            RequestStatus::Failed(RequestError::Passive)
        );
        assert!(
            f.rx.try_recv().is_err(),
            "a passive client queued a request"
        );
    }

    /// A payload that records whether it was serialized.
    struct Recorded(Arc<AtomicBool>);

    impl serde::Serialize for Recorded {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.0.store(true, Ordering::SeqCst);
            serializer.serialize_u8(1)
        }
    }

    /// A passive client fails a request without encoding it; a client
    /// granted the active role while its send checks the role encodes it
    /// then and sends it.
    #[test]
    fn a_passive_client_does_not_encode_a_request() {
        let (sender, mut rx) = MessageSender::new();
        sender.role().grant(crate::protocol::Role::Passive);
        let connected = Arc::new(AtomicBool::new(true));
        let request: Request<Recorded, u32> = Request::new(
            "root.request".into(),
            40,
            7,
            9,
            sender.clone(),
            connected.clone(),
            egui::Context::default(),
        );
        let encoded = Arc::new(AtomicBool::new(false));
        assert!(request.send(Recorded(encoded.clone())));
        assert_eq!(
            request.status(),
            RequestStatus::Failed(RequestError::Passive)
        );
        assert!(!encoded.load(Ordering::SeqCst), "the request was encoded");
        assert!(rx.try_recv().is_err());

        request.inner.gap.arm();
        let sending = {
            let (request, encoded) = (request.clone(), encoded.clone());
            std::thread::spawn(move || request.send(Recorded(encoded)))
        };
        request.inner.gap.reached.wait();
        assert!(!encoded.load(Ordering::SeqCst), "encoded while passive");
        sender.role().grant(crate::protocol::Role::Active);
        request.inner.gap.release.set();
        assert!(sending.join().unwrap());
        assert!(encoded.load(Ordering::SeqCst));
        assert_eq!(request.status(), RequestStatus::Pending);
        assert!(matches!(
            rx.try_recv(),
            Ok(Some(ChannelMessage::Request(40, 7, _, _)))
        ));
    }

    /// A payload whose conversion clears the request it is sent with.
    struct Clearing(Request<u32, u32>);

    impl From<Clearing> for u32 {
        fn from(value: Clearing) -> u32 {
            value.0.clear();
            1
        }
    }

    /// A client granted the active role between the two role checks of a
    /// send encodes the payload outside the slot lock: a conversion that
    /// uses the same request does not deadlock.
    #[test]
    fn a_conversion_granted_the_active_role_runs_outside_the_lock() {
        let (sender, mut rx) = MessageSender::new();
        sender.role().grant(crate::protocol::Role::Passive);
        let connected = Arc::new(AtomicBool::new(true));
        let request: Request<u32, u32> = Request::new(
            "root.request".into(),
            40,
            7,
            9,
            sender.clone(),
            connected,
            egui::Context::default(),
        );
        // A failed result, so that `clear` takes the lock.
        assert!(request.send(Clearing(request.clone())));
        assert_eq!(
            request.status(),
            RequestStatus::Failed(RequestError::Passive)
        );

        request.inner.gap.arm();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        {
            let request = request.clone();
            std::thread::spawn(move || {
                let sent = request.send(Clearing(request.clone()));
                done_tx.send(sent).unwrap();
            });
        }
        request.inner.gap.reached.wait();
        sender.role().grant(crate::protocol::Role::Active);
        request.inner.gap.release.set();
        let sent = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the send deadlocked");
        assert!(sent);
        assert_eq!(request.status(), RequestStatus::Pending);
        assert!(matches!(
            rx.try_recv(),
            Ok(Some(ChannelMessage::Request(40, 7, _, _)))
        ));
    }

    /// A send that read the role of an earlier, active connection must not
    /// go out on a passive connection that was granted meanwhile: the
    /// passive client drops the message, and the request would stay pending
    /// until the connection ends.
    #[test]
    fn a_send_racing_a_passive_grant_is_not_left_pending() {
        let (sender, mut rx) = MessageSender::new();
        sender.role().grant(crate::protocol::Role::Active);
        let connected = Arc::new(AtomicBool::new(false));
        let request: Request<String, u32> = Request::new(
            "root.request".into(),
            40,
            7,
            9,
            sender.clone(),
            connected.clone(),
            egui::Context::default(),
        );
        request.inner.gap.arm();
        let sending = {
            let request = request.clone();
            std::thread::spawn(move || request.send("question"))
        };
        request.inner.gap.reached.wait();
        // The next connection is passive: its grant comes before it is
        // published.
        sender.role().grant(crate::protocol::Role::Passive);
        connected.store(true, Ordering::SeqCst);
        request.inner.gap.release.set();
        assert!(sending.join().unwrap());
        assert_ne!(request.status(), RequestStatus::Pending);
        assert!(rx.try_recv().is_err(), "the request was queued");
    }
}
