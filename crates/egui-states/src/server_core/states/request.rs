//! The server core of a request: it hands the client's requests to the
//! callback workers and sends the answers back.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bytes::Bytes;
use parking_lot::Mutex;

use crate::protocol::request::RequestFailure;
use crate::protocol::{ServerHeader, check_value_size};
use crate::server_core::net::sender::MessageSender;
use crate::server_core::signals::SignalsManager;

/// One request of the client, attached to its change in the
/// [`SignalsManager`], so the worker that runs its handler finds it.
pub(crate) struct Ticket {
    number: u32,
    /// The generation of the core when the request arrived; a disconnect
    /// makes it stale.
    generation: u64,
    cancelled: AtomicBool,
}

pub(crate) struct RequestCore {
    pub(crate) name: String,
    id: u64,
    req_type: u32,
    resp_type: u32,
    sender: MessageSender,
    connected: Arc<AtomicBool>,
    signals: SignalsManager,
    /// Whether a handler is set; read by the reader without a lock.
    has_handler: AtomicBool,
    /// The latest request of the client, waiting or running: the only one
    /// the client can cancel. Answers are sent under this lock, so a reset
    /// cannot slip between the check of a ticket and its send.
    latest: Mutex<Option<Arc<Ticket>>>,
    /// Bumped by every disconnect, so answers to the requests of a closed
    /// connection are dropped.
    generation: AtomicU64,
}

impl RequestCore {
    pub(crate) fn new(
        name: String,
        id: u64,
        req_type: u32,
        resp_type: u32,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
        signals: SignalsManager,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            id,
            req_type,
            resp_type,
            sender,
            connected,
            signals,
            has_handler: AtomicBool::new(false),
            latest: Mutex::new(None),
            generation: AtomicU64::new(0),
        })
    }

    /// Records whether a handler answers the requests; without one they are
    /// answered with "no handler" at once.
    pub(crate) fn set_handler(&self, has_handler: bool) {
        self.has_handler.store(has_handler, Ordering::Release);
    }

    /// Takes a request of the client from the reader.
    ///
    /// Returns an error to log when the request has the wrong type; the
    /// client is told as well.
    pub(crate) fn receive(&self, type_id: u32, number: u32, value: Bytes) -> Result<(), String> {
        if type_id != self.req_type {
            let message = format!("Type id mismatch for Request: {}", self.name);
            self.send_failure(number, RequestFailure::Protocol, &message);
            return Err(message);
        }
        if !self.has_handler.load(Ordering::Acquire) {
            self.send_failure(number, RequestFailure::NoHandler, "");
            return Ok(());
        }
        let ticket = Arc::new(Ticket {
            number,
            generation: self.generation.load(Ordering::Acquire),
            cancelled: AtomicBool::new(false),
        });
        *self.latest.lock() = Some(ticket.clone());
        // A pending request that was cancelled is replaced: the state is in
        // single mode.
        if !self.signals.set_attached(self.id, value, ticket) {
            self.send_failure(number, RequestFailure::NoHandler, "");
        }
        Ok(())
    }

    /// The client stopped waiting for request `number`.
    pub(crate) fn cancel(&self, number: u32) {
        if let Some(ticket) = self.latest.lock().as_ref()
            && ticket.number == number
        {
            ticket.cancelled.store(true, Ordering::Release);
        }
    }

    /// Forgets the requests of a closed connection.
    pub(crate) fn reset(&self) {
        let mut latest = self.latest.lock();
        self.generation.fetch_add(1, Ordering::AcqRel);
        *latest = None;
    }

    /// The request the calling worker delivers. Only a worker that runs the
    /// callbacks of this state may ask.
    fn current(&self) -> Option<Arc<Ticket>> {
        self.signals
            .attachment(self.id)
            .and_then(|attachment| attachment.downcast::<Ticket>().ok())
    }

    fn is_live(&self, ticket: &Ticket) -> bool {
        !ticket.cancelled.load(Ordering::Acquire)
            && ticket.generation == self.generation.load(Ordering::Acquire)
    }

    /// Whether the worker should run the handler for the request it
    /// delivers: false for a request that was cancelled before it started,
    /// or that belongs to a closed connection.
    pub(crate) fn begin(&self) -> bool {
        self.current().is_some_and(|ticket| self.is_live(&ticket))
    }

    /// Sends `answer` to the request the calling worker delivers, unless the
    /// client stopped waiting for it.
    ///
    /// An answer that cannot be sent, such as one over the value size limit,
    /// is replaced by a handler failure and returned as an error to report:
    /// on an error the request is failed already.
    pub(crate) fn answer(&self, answer: &[u8]) -> Result<(), String> {
        let sent = check_value_size(&self.name, answer.len()).and_then(|()| {
            let Some(ticket) = self.current() else {
                return Ok(());
            };
            let _latest = self.latest.lock();
            if self.is_live(&ticket) && self.connected.load(Ordering::Acquire) {
                let message = ServerHeader::serialize_request_done(
                    self.id,
                    self.resp_type,
                    ticket.number,
                    answer,
                )
                .map_err(str::to_owned)?;
                self.sender.send(message);
            }
            Ok(())
        });
        if let Err(error) = &sent {
            self.fail(
                RequestFailure::Handler,
                &format!("the answer could not be sent: {error}"),
            );
        }
        sent
    }

    /// Ends the request the calling worker delivers without an answer,
    /// unless the client stopped waiting for it.
    pub(crate) fn fail(&self, failure: RequestFailure, message: &str) {
        let Some(ticket) = self.current() else {
            return;
        };
        let _latest = self.latest.lock();
        if self.is_live(&ticket) && self.connected.load(Ordering::Acquire) {
            self.send_failure(ticket.number, failure, message);
        }
    }

    fn send_failure(&self, number: u32, failure: RequestFailure, message: &str) {
        if let Ok(message) =
            ServerHeader::serialize_request_failed(self.id, number, failure, message)
        {
            self.sender.send(message);
        }
    }
}

#[cfg(all(test, feature = "server"))]
mod tests {
    use super::*;
    use crate::protocol::VALUE_MAX_SIZE;
    use crate::server_core::net::sender::MessageReceiver;
    use crate::server_core::signals::Claim;

    const ID: u64 = 40;
    const REQ: u32 = 7;
    const RESP: u32 = 9;

    fn core() -> (Arc<RequestCore>, SignalsManager, MessageReceiver) {
        let (sender, receiver) = MessageSender::new();
        let signals = SignalsManager::new();
        signals.set_register(ID, true, false);
        let core = RequestCore::new(
            "root.request".into(),
            ID,
            REQ,
            RESP,
            sender,
            Arc::new(AtomicBool::new(true)),
            signals.clone(),
        );
        core.set_handler(true);
        (core, signals, receiver)
    }

    fn next(receiver: &mut MessageReceiver) -> (ServerHeader, Vec<u8>) {
        let (message, _) = receiver
            .try_recv()
            .expect("expected a queued message")
            .expect("expected a message, not a close request");
        let bytes = message.into_bytes();
        let (header, payload) = postcard::take_from_bytes::<ServerHeader>(&bytes).unwrap();
        (header, payload.to_vec())
    }

    fn failure(receiver: &mut MessageReceiver) -> (u32, RequestFailure, String) {
        match next(receiver) {
            (ServerHeader::RequestFailed(ID, number, failure, _), payload) => {
                let message = match failure {
                    RequestFailure::NoHandler => String::new(),
                    _ => postcard::from_bytes(&payload).unwrap(),
                };
                (number, failure, message)
            }
            _ => panic!("expected a failed request"),
        }
    }

    /// Claims the pending request, like a worker.
    fn claim(signals: &SignalsManager, last: Option<u64>) -> Bytes {
        match signals.claim(last, Some(std::time::Instant::now())) {
            Claim::Ready(ID, value, _) => value,
            _ => panic!("expected a pending request"),
        }
    }

    #[test]
    fn a_request_is_answered_with_its_number() {
        let (core, signals, mut receiver) = core();
        core.receive(REQ, 3, Bytes::from_static(b"x")).unwrap();
        assert_eq!(claim(&signals, None), Bytes::from_static(b"x"));
        assert!(core.begin());
        core.answer(&[5]).unwrap();
        match next(&mut receiver) {
            (ServerHeader::RequestDone(ID, RESP, 3, 1), payload) => assert_eq!(payload, [5]),
            _ => panic!("expected the answer"),
        }
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn without_a_handler_a_request_is_answered_at_once() {
        let (core, signals, mut receiver) = core();
        core.set_handler(false);
        core.receive(REQ, 1, Bytes::new()).unwrap();
        assert_eq!(
            failure(&mut receiver),
            (1, RequestFailure::NoHandler, String::new())
        );
        assert!(signals.try_claim(None).is_none());

        // A state nobody consumes is answered the same way.
        core.set_handler(true);
        signals.set_register(ID, false, false);
        core.receive(REQ, 2, Bytes::new()).unwrap();
        assert_eq!(
            failure(&mut receiver),
            (2, RequestFailure::NoHandler, String::new())
        );
    }

    /// A handler removed while its request waits leaves the request
    /// waiting, so the worker answers it with `NoHandler`.
    #[test]
    fn a_request_waiting_when_its_handler_is_removed_stays_to_be_answered() {
        let (core, signals, mut receiver) = core();
        core.receive(REQ, 5, Bytes::new()).unwrap();
        core.set_handler(false);
        claim(&signals, None);
        assert!(core.begin());
        core.fail(RequestFailure::NoHandler, "");
        assert_eq!(
            failure(&mut receiver),
            (5, RequestFailure::NoHandler, String::new())
        );
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn a_request_of_the_wrong_type_is_a_protocol_failure() {
        let (core, signals, mut receiver) = core();
        assert!(core.receive(REQ + 1, 4, Bytes::new()).is_err());
        let (number, kind, message) = failure(&mut receiver);
        assert_eq!((number, kind), (4, RequestFailure::Protocol));
        assert!(message.contains("root.request"), "{message}");
        assert!(signals.try_claim(None).is_none());
    }

    #[test]
    fn a_cancel_before_the_start_skips_the_request() {
        let (core, signals, mut receiver) = core();
        core.receive(REQ, 1, Bytes::new()).unwrap();
        core.cancel(1);
        claim(&signals, None);
        assert!(!core.begin());
        // A cancel of another number changes nothing.
        core.receive(REQ, 2, Bytes::new()).unwrap();
        core.cancel(1);
        claim(&signals, Some(ID));
        assert!(core.begin());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn a_cancel_while_running_drops_the_answer() {
        let (core, signals, mut receiver) = core();
        core.receive(REQ, 1, Bytes::new()).unwrap();
        claim(&signals, None);
        assert!(core.begin());
        core.cancel(1);
        core.answer(&[1]).unwrap();
        core.fail(RequestFailure::Handler, "late");
        assert!(receiver.try_recv().is_err());
    }

    /// The client may send again right after a cancel, so the cancelled
    /// request still runs while the next one waits; only the next one is
    /// answered.
    #[test]
    fn a_request_sent_after_a_cancel_waits_for_the_running_one() {
        let (core, signals, mut receiver) = core();
        core.receive(REQ, 1, Bytes::from_static(b"first")).unwrap();
        claim(&signals, None);
        core.cancel(1);
        core.receive(REQ, 2, Bytes::from_static(b"second")).unwrap();
        // The id stays claimed while the first handler runs.
        assert!(signals.try_claim(None).is_none());
        core.answer(&[1]).unwrap();
        assert_eq!(claim(&signals, Some(ID)), Bytes::from_static(b"second"));
        assert!(core.begin());
        core.answer(&[2]).unwrap();
        assert!(matches!(
            next(&mut receiver).0,
            ServerHeader::RequestDone(ID, RESP, 2, _)
        ));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn a_reset_drops_the_answer_of_a_running_request() {
        let (core, signals, mut receiver) = core();
        core.receive(REQ, 1, Bytes::new()).unwrap();
        claim(&signals, None);
        core.reset();
        assert!(!core.begin());
        core.answer(&[1]).unwrap();
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn an_oversized_answer_is_a_handler_failure() {
        let (core, signals, mut receiver) = core();
        core.receive(REQ, 1, Bytes::new()).unwrap();
        claim(&signals, None);
        assert!(core.answer(&vec![0; VALUE_MAX_SIZE + 1]).is_err());
        let (number, kind, message) = failure(&mut receiver);
        assert_eq!((number, kind), (1, RequestFailure::Handler));
        assert!(
            message.starts_with("the answer could not be sent"),
            "{message}"
        );
        assert!(receiver.try_recv().is_err(), "the request failed twice");
    }

    #[test]
    fn each_failure_kind_is_sent_with_its_message() {
        for kind in [
            RequestFailure::Rejected,
            RequestFailure::Handler,
            RequestFailure::Protocol,
        ] {
            let (core, signals, mut receiver) = core();
            core.receive(REQ, 1, Bytes::new()).unwrap();
            claim(&signals, None);
            core.fail(kind, "reason");
            assert_eq!(failure(&mut receiver), (1, kind, "reason".to_owned()));
        }
    }
}
