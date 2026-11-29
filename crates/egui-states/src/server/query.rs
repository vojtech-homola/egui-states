//! Server handle of a server-to-client question.

use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::Typed;
use crate::protocol::cut_failure_message;
use crate::server_core::states::query::{Outcome, QueryCore, QueryFault, TIMEOUT_MESSAGE};

use super::Result;
use super::state_server::{StateServer, deserialize_bytes, serialize_bytes};

/// Why [`Query::ask`] returned without an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueryError {
    /// No client was connected when the question was asked.
    NotConnected,
    /// The connection ended, or another client took it over, before the
    /// client answered.
    Disconnected,
    /// [`Query::cancel`] withdrew the question.
    Cancelled,
    /// The question, or the client's answer, is larger than 1 MiB.
    TooLarge,
    /// The client did not answer within the timeout; the question was
    /// withdrawn.
    Timeout,
    /// A message could not be encoded or decoded on either side, or the
    /// client and the server disagree about the state.
    Protocol(String),
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The Python server raises the same messages.
        let fault = match self {
            Self::NotConnected => QueryFault::NotConnected,
            Self::Disconnected => QueryFault::Disconnected,
            Self::Cancelled => QueryFault::Cancelled,
            Self::TooLarge => QueryFault::TooLarge,
            Self::Timeout => return f.write_str(TIMEOUT_MESSAGE),
            Self::Protocol(message) => return write!(f, "protocol error: {message}"),
        };
        fault.fmt(f)
    }
}

impl std::error::Error for QueryError {}

impl From<QueryFault> for QueryError {
    fn from(fault: QueryFault) -> Self {
        match fault {
            QueryFault::NotConnected => Self::NotConnected,
            QueryFault::Disconnected => Self::Disconnected,
            QueryFault::Cancelled => Self::Cancelled,
            QueryFault::TooLarge => Self::TooLarge,
            QueryFault::Protocol(message) => Self::Protocol(message),
        }
    }
}

/// A server-to-client question, answered by the client UI.
///
/// [`Self::ask`] puts a question to the client and blocks until the UI
/// answers it with `Query::answer` on the client, or the question ends
/// otherwise; [`Self::send`] puts one nobody waits for, such as a notice. The
/// client holds one question at a time; the others wait for their turn, in
/// the order of the calls, and both kinds share it.
///
/// What was queued before the call of `ask()` or `send()` reaches the
/// client before the question, except for low-priority states, the later
/// parts of an `Image` update split with `max_lines` that does not wait,
/// file transfer data, and work handed to another thread. A question asked
/// while a new connection is synchronized waits for the end of the sync. A
/// question that waits for its turn also follows the later changes made
/// before it is sent.
///
/// The client answers only the question it read last: a UI must call
/// `get()` or `read()` before `answer()`, also for a `()` question, and an
/// `answer()` on a question it never read returns `false` and logs a
/// warning.
///
/// ```no_run
/// # use egui_states::server::{Query, QueryError, StateServer};
/// # fn main() -> egui_states::server::Result<()> {
/// # let server = StateServer::new()?;
/// let confirm = Query::<String, bool>::new(&server, "root.confirm", 1)?;
/// # server.finalize()?;
/// match confirm.ask("Delete the file?".to_owned(), None) {
///     Ok(true) => println!("deleted"),
///     Ok(false) => println!("kept"),
///     Err(QueryError::NotConnected) => println!("nobody to ask"),
///     Err(error) => println!("no answer: {error}"),
/// }
/// // A notice nobody waits for; false when it cannot be queued.
/// confirm.send("Saved.".to_owned());
/// # Ok(())
/// # }
/// ```
pub struct Query<Req, Resp = ()> {
    core: Arc<QueryCore>,
    _type: PhantomData<fn(Req) -> Resp>,
    #[cfg(all(test, feature = "client"))]
    id: u64,
}

impl<Req, Resp> Clone for Query<Req, Resp> {
    fn clone(&self) -> Self {
        Self {
            core: self.core.clone(),
            _type: PhantomData,
            #[cfg(all(test, feature = "client"))]
            id: self.id,
        }
    }
}

impl<Req, Resp> Query<Req, Resp>
where
    Req: Serialize + Typed + Send,
    Resp: for<'a> Deserialize<'a> + Typed + Send,
{
    /// Registers a query with the question type `Req` and the answer type
    /// `Resp`. `capacity` is how many questions of [`Self::send`] may be
    /// stored at once, shown or waiting, and is at least 1.
    pub fn new(server: &StateServer, name: impl Into<String>, capacity: usize) -> Result<Self> {
        let (_id, core) = server.add_query::<Req, Resp>(name.into(), capacity)?;
        Ok(Self {
            core,
            _type: PhantomData,
            #[cfg(all(test, feature = "client"))]
            id: _id,
        })
    }

    /// Asks the client `question` and waits for its answer.
    ///
    /// Without a `timeout` this blocks until the client answers or
    /// disconnects, or [`Self::cancel`] is called: there is no "no handler"
    /// case, so a client that never answers blocks it for good. With the
    /// heartbeat disabled, a client that vanished without closing the
    /// connection is not noticed either. After the `timeout` the question is
    /// withdrawn and [`QueryError::Timeout`] returned; an answer that arrived
    /// first wins. A `timeout` too long for the clock to represent, such as
    /// [`Duration::MAX`], waits without end.
    ///
    /// The question waits for its turn after the questions queued before
    /// it, and a [`Self::send`] question has no timeout, so one the UI never
    /// answers holds the turn of every later question.
    ///
    /// Don't call it from a thread of an async runtime. Inside a callback it
    /// holds that worker while it waits; the answer needs no worker.
    pub fn ask(
        &self,
        question: Req,
        timeout: Option<Duration>,
    ) -> std::result::Result<Resp, QueryError> {
        let question = serialize_bytes(&question)
            .map_err(|error| QueryError::Protocol(error.message().to_owned()))?;
        // A deadline too far to represent is no deadline.
        let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        let number = self.core.enqueue(question)?;
        let outcome = self
            .core
            .wait(number, deadline)
            .or_else(|| self.core.withdraw(number))
            .ok_or(QueryError::Timeout)?;
        match outcome {
            Outcome::Answer(answer) => deserialize_bytes::<Resp>(&answer).map_err(|error| {
                let message = format!("the answer could not be decoded: {error}");
                QueryError::Protocol(cut_failure_message(&message).into_owned())
            }),
            Outcome::Failed(fault) => Err(fault.into()),
        }
    }

    /// Puts `question` to the client without waiting for an answer.
    ///
    /// It returns `false` and queues nothing when no client is connected,
    /// the question is larger than 1 MiB or cannot be encoded, or the stored
    /// questions of `send()` fill the capacity given to [`Self::new`]. It
    /// has no timeout: a question the UI never answers holds the turn of
    /// every later question, `ask()` included, until the client disconnects
    /// or [`Self::cancel`] is called. Errors the client reports for it are
    /// logged as errors.
    pub fn send(&self, question: Req) -> bool {
        match serialize_bytes(&question) {
            Ok(question) => self.core.send(question),
            Err(_) => false,
        }
    }
}

impl<Req, Resp> Query<Req, Resp> {
    /// Whether a question is shown on the client or waits for its turn.
    pub fn is_busy(&self) -> bool {
        self.core.is_busy()
    }

    /// Withdraws every question: the client stops showing its question, and
    /// every waiting [`Self::ask`] returns [`QueryError::Cancelled`].
    pub fn cancel(&self) {
        self.core.cancel();
    }
}

#[cfg(all(test, feature = "client"))]
impl<Req, Resp> Query<Req, Resp> {
    /// The id the client answers to.
    pub(super) fn id(&self) -> u64 {
        self.id
    }
}
