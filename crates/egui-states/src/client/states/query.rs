//! The client handle of a query: a question from the server, answered by the
//! UI.

use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::client::contexts::Contexts;
use crate::client::messages::{ChannelMessage, MessageSender};
use crate::protocol::query::QueryFailure;
use crate::protocol::{check_value_size, deserialize, to_message};

/// The question the client holds, and what the UI read.
struct Slot<Req> {
    question: Option<(u32, Req)>,
    /// The number of the question `read()` or `get()` saw last; 0 for none.
    last_read: u32,
    /// Whether a withdrawal, or a question that replaced it, removed the
    /// question numbered `last_read`. The first `answer()` after that is the
    /// normal race, not a missing read, and logs nothing; it clears the flag.
    read_withdrawn: bool,
}

/// What all clones of a query handle share.
struct Inner<Req> {
    name: String,
    id: u64,
    question_type: u32,
    answer_type: u32,
    sender: MessageSender,
    context: Contexts,
    /// The number of the question held now; 0 for none. Changed only while
    /// the slot is locked.
    current: AtomicU32,
    slot: Mutex<Slot<Req>>,
}

impl<Req> Inner<Req> {
    fn fail(&self, number: u32, failure: QueryFailure, message: String) {
        self.sender.send(ChannelMessage::QueryFailed(
            self.id, number, failure, message,
        ));
    }
}

/// Capacity of a [`Query`] created in a `queue` scope (`#[state(queue)]`):
/// how many questions of the server's `send()` it stores at once. Without
/// the scope it stores one. The capacity is the server's alone.
pub const QUERY_QUEUE: usize = 100;

/// A question from the server, answered by the UI.
///
/// The server's `ask()` waits for the answer, and its `send()` puts a
/// question nobody waits for. The client holds one question at a time, and
/// the server sends the next one after the answer.
///
/// [`Self::answer`] answers only the question [`Self::read`] or
/// [`Self::get`] saw last, so a click never answers a question the UI did not
/// show. A `()` question still needs `get()` or `read()` before `answer()`.
/// An `answer()` on a question that was never read returns `false` and logs a
/// warning; one on a question the server withdrew or replaced after the read
/// returns `false` silently.
///
/// ```no_run
/// # fn ui(ctx: &egui::Context, confirm: &egui_states::Query<String, bool>) {
/// if let Some(text) = confirm.get() {
///     egui::Window::new("Confirm").show(ctx, |ui| {
///         ui.label(text);
///         if ui.button("OK").clicked() {
///             confirm.answer(true);
///         }
///         if ui.button("Cancel").clicked() {
///             confirm.answer(false);
///         }
///     });
/// }
/// # }
/// ```
///
/// [`Self::is_pending`] is one atomic load. When the connection ends the
/// question is dropped; the server's `ask()` fails then. Arrivals and
/// withdrawals repaint, and so does an answer. Two widgets that use the same
/// field see the same question.
pub struct Query<Req, Resp = ()> {
    inner: Arc<Inner<Req>>,
    phantom: PhantomData<fn(Resp)>,
}

impl<Req, Resp> Query<Req, Resp> {
    pub(crate) fn new(
        name: String,
        id: u64,
        question_type: u32,
        answer_type: u32,
        sender: MessageSender,
        context: impl Into<Contexts>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                name,
                id,
                question_type,
                answer_type,
                sender,
                context: context.into(),
                current: AtomicU32::new(0),
                slot: Mutex::new(Slot {
                    question: None,
                    last_read: 0,
                    read_withdrawn: false,
                }),
            }),
            phantom: PhantomData,
        }
    }

    /// Returns whether the client holds a question; one atomic load.
    ///
    /// It does not count as reading the question.
    pub fn is_pending(&self) -> bool {
        self.inner.current.load(Ordering::Acquire) != 0
    }

    /// Looks at the question without copying it, and marks it as read, so
    /// [`Self::answer`] answers it; `None` without a question.
    ///
    /// Do not call this handle or a clone of it from `f`, other than
    /// [`Self::is_pending`]: the question is locked while `f` runs, so a
    /// nested `answer`, `read` or `get` waits for `f` forever.
    pub fn read<R>(&self, f: impl FnOnce(&Req) -> R) -> Option<R> {
        if !self.is_pending() {
            return None;
        }
        let mut slot = self.inner.slot.lock();
        let slot = &mut *slot;
        let (number, question) = slot.question.as_ref()?;
        slot.last_read = *number;
        slot.read_withdrawn = false;
        Some(f(question))
    }

    /// Returns a copy of the question and marks it as read, so
    /// [`Self::answer`] answers it; `None` without a question.
    pub fn get(&self) -> Option<Req>
    where
        Req: Clone,
    {
        self.read(Req::clone)
    }
}

impl<Req, Resp: Serialize> Query<Req, Resp> {
    /// Answers the question [`Self::read`] or [`Self::get`] saw last.
    ///
    /// Returns `true` when the answer was sent; the question is gone then.
    /// Returns `false` and sends nothing when no question is held, none was
    /// read, or the server withdrew or replaced the question after the read.
    /// An answer to a question that was never read also logs a warning: the
    /// server would wait without a hint otherwise.
    ///
    /// An answer over the value size limit (1 MiB) is not sent: the question
    /// is gone, the server's `ask()` fails with `TooLarge`, a warning is
    /// logged and `false` returned. The `Into<Resp>` parameter accepts values
    /// that convert to the answer type.
    pub fn answer(&self, value: impl Into<Resp>) -> bool {
        if !self.is_pending() {
            return false;
        }
        let data = to_message(value.into());
        let sent = {
            let mut slot = self.inner.slot.lock();
            let number = match &slot.question {
                None => return false,
                Some((number, _)) if *number == slot.last_read => *number,
                Some(_) => {
                    // The click meant the withdrawn question; excused once.
                    if slot.read_withdrawn {
                        slot.read_withdrawn = false;
                    } else {
                        log::warn!(
                            target: crate::LOG_TARGET,
                            "answer() on Query '{}' without reading the question; call get() or read() first",
                            self.inner.name
                        );
                    }
                    return false;
                }
            };
            let sent = match check_value_size(&self.inner.name, data.len()) {
                Ok(()) => {
                    self.inner.sender.send(ChannelMessage::QueryAnswer(
                        self.inner.id,
                        self.inner.answer_type,
                        number,
                        data,
                    ));
                    true
                }
                Err(error) => {
                    log::warn!(target: crate::LOG_TARGET, "{error}, the answer was not sent");
                    self.inner
                        .fail(number, QueryFailure::TooLarge, String::new());
                    false
                }
            };
            slot.question = None;
            slot.read_withdrawn = false;
            self.inner.current.store(0, Ordering::Release);
            sent
        };
        self.inner.context.request_repaint();
        sent
    }
}

impl<Req, Resp> Clone for Query<Req, Resp> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            phantom: PhantomData,
        }
    }
}

/// What the receive task does with a query state.
pub(crate) trait UpdateQuery: Send + Sync {
    /// Holds question `number`. One that does not decode is answered with a
    /// failure, and the error returned.
    fn question(&self, type_id: u32, number: u32, data: &[u8]) -> Result<(), String>;
    /// Drops question `number` if it is held.
    fn withdraw(&self, number: u32);
    /// Drops the question and what was read, because the connection ended.
    fn disconnected(&self);
}

impl<Req, Resp> UpdateQuery for Query<Req, Resp>
where
    Req: for<'a> Deserialize<'a> + Send + Sync,
{
    fn question(&self, type_id: u32, number: u32, data: &[u8]) -> Result<(), String> {
        let question = if type_id != self.inner.question_type {
            Err(format!("Type id mismatch for Query: {}", self.inner.name))
        } else {
            deserialize::<Req>(data)
                .map_err(|error| format!("Parse error: {} for query: {}", error, self.inner.name))
        };
        let question = match question {
            Ok(question) => question,
            Err(message) => {
                // The server's `ask()` would wait for good otherwise.
                self.inner
                    .fail(number, QueryFailure::Protocol, message.clone());
                return Err(message);
            }
        };
        let mut slot = self.inner.slot.lock();
        // The server sends one question at a time; one that replaces the
        // held question is a server bug, handled like a withdrawal.
        if let Some((held, _)) = &slot.question
            && *held == slot.last_read
        {
            slot.read_withdrawn = true;
        }
        slot.question = Some((number, question));
        self.inner.current.store(number, Ordering::Release);
        Ok(())
    }

    fn withdraw(&self, number: u32) {
        let mut slot = self.inner.slot.lock();
        if !matches!(&slot.question, Some((held, _)) if *held == number) {
            return;
        }
        slot.read_withdrawn = number == slot.last_read;
        slot.question = None;
        self.inner.current.store(0, Ordering::Release);
    }

    fn disconnected(&self) {
        let held = {
            let mut slot = self.inner.slot.lock();
            slot.last_read = 0;
            slot.read_withdrawn = false;
            self.inner.current.store(0, Ordering::Release);
            slot.question.take().is_some()
        };
        if held {
            self.inner.context.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{MessageData, VALUE_MAX_SIZE, serialize};
    use tokio::sync::mpsc::UnboundedReceiver;

    type Receiver = UnboundedReceiver<Option<ChannelMessage>>;

    const ID: u64 = 42;
    const QUESTION: u32 = 7;
    const ANSWER: u32 = 9;

    struct Fixture {
        query: Query<String, String>,
        rx: Receiver,
        context: egui::Context,
    }

    fn fixture() -> Fixture {
        let (sender, rx) = MessageSender::new();
        let context = egui::Context::default();
        let query = Query::new(
            "root.dialog".into(),
            ID,
            QUESTION,
            ANSWER,
            sender,
            context.clone(),
        );
        Fixture { query, rx, context }
    }

    fn encoded(text: &str) -> Vec<u8> {
        serialize::<_, 16>(&text).unwrap().as_slice().to_vec()
    }

    fn ask(query: &Query<String, String>, number: u32, text: &str) {
        query.question(QUESTION, number, &encoded(text)).unwrap();
    }

    #[derive(Debug, PartialEq)]
    enum Sent {
        Answer(u32, Vec<u8>),
        Failed(u32, QueryFailure, String),
    }

    fn sent(rx: &mut Receiver) -> Vec<Sent> {
        let mut sent = Vec::new();
        while let Ok(message) = rx.try_recv() {
            sent.push(match message {
                Some(ChannelMessage::QueryAnswer(ID, ANSWER, number, data)) => {
                    Sent::Answer(number, data.as_slice().to_vec())
                }
                Some(ChannelMessage::QueryFailed(ID, number, failure, message)) => {
                    Sent::Failed(number, failure, message)
                }
                _ => panic!("unexpected message"),
            });
        }
        sent
    }

    #[test]
    fn a_question_is_answered_after_it_was_read() {
        if crate::test_support::isolated() {
            return;
        }
        let warnings = crate::test_support::client_logs(log::Level::Warn);
        let mut f = fixture();
        assert!(!f.query.is_pending());
        ask(&f.query, 1, "name?");
        assert!(f.query.is_pending());

        // Without a read the answer is refused, with a warning.
        assert!(!f.query.answer("x"));
        let warning = warnings.try_recv().unwrap();
        assert!(
            warning.contains("'root.dialog'") && warning.contains("get() or read()"),
            "{warning}"
        );
        assert!(sent(&mut f.rx).is_empty());
        assert!(f.query.is_pending());

        assert_eq!(f.query.read(|text| text.len()), Some(5));
        assert_eq!(f.query.get(), Some("name?".to_owned()));
        assert!(f.query.answer("Ada"));
        assert_eq!(sent(&mut f.rx), [Sent::Answer(1, encoded("Ada"))]);
        assert!(!f.query.is_pending());
        assert_eq!(f.query.get(), None);

        // Nothing pending: false, silently.
        assert!(!f.query.answer("again"));
        assert!(sent(&mut f.rx).is_empty());
        assert!(warnings.try_recv().is_err());
    }

    #[test]
    fn a_question_withdrawn_after_the_read_is_not_answered() {
        if crate::test_support::isolated() {
            return;
        }
        let warnings = crate::test_support::client_logs(log::Level::Warn);
        let mut f = fixture();
        ask(&f.query, 1, "first");
        assert!(f.query.get().is_some());
        f.query.withdraw(1);
        assert!(!f.query.is_pending());
        ask(&f.query, 2, "second");
        // The click meant the first question: refused, without a warning.
        assert!(!f.query.answer("x"));
        assert!(sent(&mut f.rx).is_empty());
        assert!(warnings.try_recv().is_err());

        // A replacing question is handled the same way.
        assert!(f.query.get().is_some());
        ask(&f.query, 3, "third");
        assert!(!f.query.answer("x"));
        assert!(warnings.try_recv().is_err());

        // Once read, the new question is answered.
        assert_eq!(f.query.get(), Some("third".to_owned()));
        assert!(f.query.answer("y"));
        assert_eq!(sent(&mut f.rx), [Sent::Answer(3, encoded("y"))]);

        // A question that was never read warns, right after a withdrawal:
        // the read 4 was withdrawn, but so was the unread 5 after it.
        ask(&f.query, 4, "fourth");
        assert!(f.query.get().is_some());
        f.query.withdraw(4);
        ask(&f.query, 5, "fifth");
        f.query.withdraw(5);
        ask(&f.query, 6, "sixth");
        assert!(!f.query.answer("z"));
        assert!(warnings.try_recv().is_ok());
        assert!(sent(&mut f.rx).is_empty());
    }

    /// The withdrawal excuses one `answer()` only: the next one on the
    /// question that was never read warns.
    #[test]
    fn a_withdrawal_excuses_one_answer() {
        if crate::test_support::isolated() {
            return;
        }
        let warnings = crate::test_support::client_logs(log::Level::Warn);
        let mut f = fixture();
        ask(&f.query, 1, "first");
        assert!(f.query.get().is_some());
        f.query.withdraw(1);
        ask(&f.query, 2, "second");
        assert!(!f.query.answer("x"));
        assert!(warnings.try_recv().is_err());
        assert!(!f.query.answer("x"));
        assert!(warnings.try_recv().is_ok());
        assert!(sent(&mut f.rx).is_empty());
    }

    #[test]
    fn a_withdrawal_of_another_number_is_ignored() {
        let mut f = fixture();
        ask(&f.query, 5, "q");
        f.query.withdraw(4);
        assert!(f.query.is_pending());
        assert!(f.query.get().is_some());
        assert!(f.query.answer("a"));
        assert_eq!(sent(&mut f.rx), [Sent::Answer(5, encoded("a"))]);
    }

    #[test]
    fn a_disconnect_drops_the_question_and_the_read() {
        let mut f = fixture();
        ask(&f.query, 1, "q");
        assert!(f.query.get().is_some());
        f.query.disconnected();
        assert!(!f.query.is_pending());
        assert!(!f.query.answer("a"));

        // A restarted server numbers from 1 again: the old read must not
        // answer the new question.
        ask(&f.query, 1, "after restart");
        assert!(!f.query.answer("a"));
        assert!(sent(&mut f.rx).is_empty());
        assert!(f.query.get().is_some());
        assert!(f.query.answer("b"));
        assert_eq!(sent(&mut f.rx), [Sent::Answer(1, encoded("b"))]);
    }

    #[test]
    fn a_question_that_does_not_decode_is_a_protocol_failure() {
        let mut f = fixture();
        let error = f
            .query
            .question(QUESTION + 1, 1, &encoded("q"))
            .unwrap_err();
        assert!(error.contains("root.dialog"), "{error}");
        assert_eq!(
            sent(&mut f.rx),
            [Sent::Failed(1, QueryFailure::Protocol, error)]
        );
        assert!(!f.query.is_pending());

        let error = f.query.question(QUESTION, 2, &[5, b'a']).unwrap_err();
        assert_eq!(
            sent(&mut f.rx),
            [Sent::Failed(2, QueryFailure::Protocol, error)]
        );
        assert!(!f.query.is_pending());
    }

    #[test]
    fn an_answer_too_large_fails_the_question() {
        let mut f = fixture();
        ask(&f.query, 1, "q");
        f.query.get();
        assert!(!f.query.answer("x".repeat(VALUE_MAX_SIZE + 1)));
        assert_eq!(
            sent(&mut f.rx),
            [Sent::Failed(1, QueryFailure::TooLarge, String::new())]
        );
        assert!(!f.query.is_pending());
    }

    #[test]
    fn a_unit_query_needs_a_read_too() {
        let (sender, mut rx) = MessageSender::new();
        let query: Query<(), ()> = Query::new(
            "root.unit".into(),
            ID,
            1,
            1,
            sender,
            egui::Context::default(),
        );
        query.question(1, 1, &[]).unwrap();
        assert!(!query.answer(()));
        assert_eq!(query.get(), Some(()));
        assert!(query.answer(()));
        match rx.try_recv() {
            Ok(Some(ChannelMessage::QueryAnswer(ID, 1, 1, data))) => {
                assert_eq!(data.as_slice(), MessageData::new().as_slice())
            }
            _ => panic!("expected an answer"),
        }
    }

    #[test]
    fn an_answer_and_a_disconnect_repaint() {
        let f = fixture();
        let repainted = || {
            let requested = f.context.has_requested_repaint();
            let mut output = f.context.run_ui(egui::RawInput::default(), |_| {});
            output.textures_delta.clear();
            requested
        };
        let settle = || {
            for _ in 0..10 {
                if !repainted() {
                    break;
                }
            }
        };
        settle();
        ask(&f.query, 1, "q");
        f.query.get();
        assert!(f.query.answer("a"));
        assert!(repainted());
        ask(&f.query, 2, "q");
        f.query.disconnected();
        assert!(repainted());
        settle();
        // Nothing held: nothing changes.
        f.query.disconnected();
        assert!(!f.query.answer("b"));
        assert!(!repainted());
    }
}
