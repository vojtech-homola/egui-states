//! The server core of a query: it puts the server's questions to the client
//! one at a time and hands the answers back to the threads that wait.
//!
//! Every decision is taken under one lock, the lane, and every message is
//! sent while it is held, so the order of the messages on the normal lane is
//! the order of the decisions.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use bytes::Bytes;
use parking_lot::{Condvar, Mutex};

use crate::hashing::NoHashMap;
use crate::protocol::query::QueryFailure;
use crate::protocol::{ServerHeader, check_value_size, cut_failure_message};
use crate::server_core::net::sender::MessageSender;

/// Why a question of [`QueryCore::enqueue`] got no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum QueryFault {
    /// No client was connected when the question was asked.
    NotConnected,
    /// The connection ended before an answer arrived.
    Disconnected,
    /// [`QueryCore::cancel`] withdrew the question.
    Cancelled,
    /// The question, or the client's answer, is larger than a value may be.
    TooLarge,
    /// A message could not be decoded, or the ids disagree.
    Protocol(String),
}

impl fmt::Display for QueryFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConnected => f.write_str("not connected"),
            Self::Disconnected => f.write_str("the connection ended before an answer"),
            Self::Cancelled => f.write_str("the question was cancelled"),
            Self::TooLarge => f.write_str("the question or its answer exceeds the size limit"),
            Self::Protocol(message) => write!(f, "protocol error: {message}"),
        }
    }
}

/// The message of a question the client did not answer in time.
pub(crate) const TIMEOUT_MESSAGE: &str = "the client did not answer in time";

/// How a question of [`QueryCore::enqueue`] ended.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// The client's answer, still encoded.
    Answer(Bytes),
    Failed(QueryFault),
}

/// One question, from [`QueryCore::enqueue`] (asked) or [`QueryCore::send`].
struct Entry {
    number: u32,
    question: Bytes,
    asked: bool,
}

struct Lane {
    /// True from the end of a connection's sync to the end of the
    /// connection; questions are sent only while it is.
    open: bool,
    next_number: u32,
    /// The question the client holds now.
    shown: Option<Entry>,
    /// The questions that wait for their turn, in call order.
    waiting: VecDeque<Entry>,
    /// The entries of `send()` in `shown` and `waiting`.
    stored: usize,
    /// Decided outcomes not yet collected by their `ask()`.
    outcomes: NoHashMap<u32, Outcome>,
}

impl Lane {
    /// The next question number. Numbers are never reset, so a stale one
    /// cannot match within one server process; 0 means "none" to the
    /// client and is skipped.
    fn number(&mut self) -> u32 {
        let number = self.next_number;
        self.next_number = self.next_number.wrapping_add(1);
        if self.next_number == 0 {
            self.next_number = 1;
        }
        number
    }

    fn holds(&self, number: u32) -> bool {
        self.shown
            .as_ref()
            .is_some_and(|entry| entry.number == number)
    }

    /// Ends every question with `fault`: asks get it as their outcome, sends
    /// are dropped.
    fn fail_all(&mut self, fault: QueryFault) {
        let entries: Vec<Entry> = self
            .shown
            .take()
            .into_iter()
            .chain(self.waiting.drain(..))
            .collect();
        for entry in entries.into_iter().filter(|entry| entry.asked) {
            self.outcomes
                .insert(entry.number, Outcome::Failed(fault.clone()));
        }
        self.stored = 0;
    }
}

pub(crate) struct QueryCore {
    pub(crate) name: String,
    id: u64,
    question_type: u32,
    answer_type: u32,
    sender: MessageSender,
    connected: Arc<AtomicBool>,
    /// How many `send()` questions may be stored at once.
    capacity: usize,
    lane: Mutex<Lane>,
    /// Notified on every outcome.
    finished: Condvar,
}

impl QueryCore {
    pub(crate) fn new(
        name: String,
        id: u64,
        question_type: u32,
        answer_type: u32,
        sender: MessageSender,
        connected: Arc<AtomicBool>,
        capacity: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            id,
            question_type,
            answer_type,
            sender,
            connected,
            capacity,
            lane: Mutex::new(Lane {
                open: false,
                next_number: 1,
                shown: None,
                waiting: VecDeque::new(),
                stored: 0,
                outcomes: NoHashMap::default(),
            }),
            finished: Condvar::new(),
        })
    }

    /// Sends the next waiting question when the client holds none.
    fn promote(&self, lane: &mut Lane) {
        while lane.open && lane.shown.is_none() {
            let Some(entry) = lane.waiting.pop_front() else {
                return;
            };
            match ServerHeader::serialize_query(
                self.id,
                self.question_type,
                entry.number,
                &entry.question,
            ) {
                Ok(message) => {
                    self.sender.send(message);
                    lane.shown = Some(entry);
                }
                // Encoding a header into a vector does not fail; should it,
                // the question ends instead of blocking the turn.
                Err(error) => {
                    if entry.asked {
                        lane.outcomes.insert(
                            entry.number,
                            Outcome::Failed(QueryFault::Protocol(error.to_owned())),
                        );
                        self.finished.notify_all();
                    } else {
                        lane.stored -= 1;
                    }
                }
            }
        }
    }

    /// Takes the client's question back; the entry stays in `shown`.
    fn send_withdrawal(&self, lane: &Lane) {
        if let Some(entry) = &lane.shown
            && lane.open
            && let Ok(message) = ServerHeader::serialize_query_withdraw(self.id, entry.number)
        {
            self.sender.send(message);
        }
    }

    /// Queues a question of `ask()` and returns its number.
    pub(crate) fn enqueue(&self, question: Bytes) -> Result<u32, QueryFault> {
        if check_value_size(&self.name, question.len()).is_err() {
            return Err(QueryFault::TooLarge);
        }
        let mut lane = self.lane.lock();
        if !self.connected.load(Ordering::Acquire) {
            return Err(QueryFault::NotConnected);
        }
        let number = lane.number();
        lane.waiting.push_back(Entry {
            number,
            question,
            asked: true,
        });
        self.promote(&mut lane);
        Ok(number)
    }

    /// Waits for the outcome of question `number` until `until`, or without
    /// end; `None` once `until` has passed.
    pub(crate) fn wait(&self, number: u32, until: Option<Instant>) -> Option<Outcome> {
        let mut lane = self.lane.lock();
        loop {
            if let Some(outcome) = lane.outcomes.remove(&number) {
                return Some(outcome);
            }
            match until {
                Some(until) => {
                    if Instant::now() >= until {
                        return None;
                    }
                    self.finished.wait_until(&mut lane, until);
                }
                None => self.finished.wait(&mut lane),
            }
        }
    }

    /// Withdraws question `number` after a timeout or an interrupt. An
    /// outcome decided before is returned and wins.
    pub(crate) fn withdraw(&self, number: u32) -> Option<Outcome> {
        let mut lane = self.lane.lock();
        if let Some(outcome) = lane.outcomes.remove(&number) {
            return Some(outcome);
        }
        if lane.holds(number) {
            self.send_withdrawal(&lane);
            lane.shown = None;
            self.promote(&mut lane);
        } else {
            lane.waiting.retain(|entry| entry.number != number);
        }
        None
    }

    /// Queues a question nobody waits for; false when it is too large, no
    /// client is connected or the stored questions fill the capacity.
    pub(crate) fn send(&self, question: Bytes) -> bool {
        if check_value_size(&self.name, question.len()).is_err() {
            return false;
        }
        let mut lane = self.lane.lock();
        if !self.connected.load(Ordering::Acquire) || lane.stored >= self.capacity {
            return false;
        }
        let number = lane.number();
        lane.stored += 1;
        lane.waiting.push_back(Entry {
            number,
            question,
            asked: false,
        });
        self.promote(&mut lane);
        true
    }

    /// Takes the client's answer to question `number` from the reader.
    ///
    /// An answer to a question the client no longer holds is dropped. An
    /// error to log is returned for an answer of the wrong type, which fails
    /// the question.
    pub(crate) fn answer(&self, type_id: u32, number: u32, answer: Bytes) -> Result<(), String> {
        let mut lane = self.lane.lock();
        if !lane.holds(number) {
            return Ok(());
        }
        let entry = lane.shown.take().expect("the question is held");
        let mut result = Ok(());
        if entry.asked {
            let outcome = if type_id == self.answer_type {
                Outcome::Answer(answer)
            } else {
                let message = format!("Type id mismatch for the answer of Query: {}", self.name);
                result = Err(message.clone());
                Outcome::Failed(QueryFault::Protocol(message))
            };
            lane.outcomes.insert(number, outcome);
            self.finished.notify_all();
        } else {
            lane.stored -= 1;
        }
        self.promote(&mut lane);
        result
    }

    /// Takes the client's failure to answer question `number` from the
    /// reader. The client's message is cut to [`MAX_FAILURE_MESSAGE`] bytes,
    /// as the client does not have to.
    ///
    /// [`MAX_FAILURE_MESSAGE`]: crate::protocol::MAX_FAILURE_MESSAGE
    ///
    /// The failure of a question of `send()`, which nobody waits for, is
    /// returned as an error to log.
    pub(crate) fn failed(
        &self,
        number: u32,
        failure: QueryFailure,
        message: Bytes,
    ) -> Result<(), String> {
        let fault = match failure {
            QueryFailure::TooLarge => QueryFault::TooLarge,
            QueryFailure::Protocol => {
                QueryFault::Protocol(postcard::from_bytes::<String>(&message).map_or_else(
                    |_| "the client's message does not decode".to_owned(),
                    |message| cut_failure_message(&message).into_owned(),
                ))
            }
        };
        let mut lane = self.lane.lock();
        if !lane.holds(number) {
            return Ok(());
        }
        let entry = lane.shown.take().expect("the question is held");
        let result = if entry.asked {
            lane.outcomes.insert(number, Outcome::Failed(fault));
            self.finished.notify_all();
            Ok(())
        } else {
            lane.stored -= 1;
            Err(match fault {
                QueryFault::Protocol(message) => format!(
                    "the client could not answer a question of Query '{}': {message}",
                    self.name
                ),
                _ => format!(
                    "the client's answer to a question of Query '{}' is too large",
                    self.name
                ),
            })
        };
        self.promote(&mut lane);
        result
    }

    /// Withdraws every question: the shown one from the client, and every
    /// `ask()` fails with [`QueryFault::Cancelled`].
    pub(crate) fn cancel(&self) {
        let mut lane = self.lane.lock();
        if lane.shown.is_none() && lane.waiting.is_empty() {
            return;
        }
        self.send_withdrawal(&lane);
        lane.fail_all(QueryFault::Cancelled);
        self.finished.notify_all();
    }

    /// Starts sending questions once a new connection is synchronized.
    pub(crate) fn open(&self) {
        let mut lane = self.lane.lock();
        lane.open = true;
        self.promote(&mut lane);
    }

    /// Ends every question of a closed connection with
    /// [`QueryFault::Disconnected`]; nothing is sent.
    pub(crate) fn reset(&self) {
        let mut lane = self.lane.lock();
        lane.open = false;
        lane.fail_all(QueryFault::Disconnected);
        self.finished.notify_all();
    }

    /// Whether a question is shown or waits for its turn.
    pub(crate) fn is_busy(&self) -> bool {
        let lane = self.lane.lock();
        lane.shown.is_some() || !lane.waiting.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::protocol::VALUE_MAX_SIZE;
    use crate::server_core::net::sender::MessageReceiver;

    const ID: u64 = 41;
    const QUESTION: u32 = 7;
    const ANSWER: u32 = 9;

    struct Fixture {
        core: Arc<QueryCore>,
        connected: Arc<AtomicBool>,
        receiver: MessageReceiver,
    }

    fn fixture(capacity: usize) -> Fixture {
        let (sender, receiver) = MessageSender::new();
        let connected = Arc::new(AtomicBool::new(true));
        let core = QueryCore::new(
            "root.query".into(),
            ID,
            QUESTION,
            ANSWER,
            sender,
            connected.clone(),
            capacity,
        );
        core.open();
        Fixture {
            core,
            connected,
            receiver,
        }
    }

    #[derive(Debug, PartialEq)]
    enum Sent {
        Query(u32, Vec<u8>),
        Withdraw(u32),
    }

    fn sent(receiver: &mut MessageReceiver) -> Vec<Sent> {
        let mut sent = Vec::new();
        while let Ok(message) = receiver.try_recv() {
            let (message, _) = message.expect("expected a message, not a close request");
            let bytes = message.into_bytes();
            let (header, payload) = postcard::take_from_bytes::<ServerHeader>(&bytes).unwrap();
            sent.push(match header {
                ServerHeader::Query(ID, QUESTION, number, len) => {
                    assert_eq!(len as usize, payload.len());
                    Sent::Query(number, payload.to_vec())
                }
                ServerHeader::QueryWithdraw(ID, number) => Sent::Withdraw(number),
                _ => panic!("unexpected message"),
            });
        }
        sent
    }

    fn q(text: &'static [u8]) -> Bytes {
        Bytes::from_static(text)
    }

    fn answer_of(outcome: Option<Outcome>) -> Bytes {
        match outcome {
            Some(Outcome::Answer(bytes)) => bytes,
            other => panic!("expected an answer, got {other:?}"),
        }
    }

    fn fault_of(outcome: Option<Outcome>) -> QueryFault {
        match outcome {
            Some(Outcome::Failed(fault)) => fault,
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    fn failure_message(message: &str) -> Bytes {
        postcard::to_stdvec(message).unwrap().into()
    }

    #[test]
    fn an_open_lane_sends_the_question_and_returns_the_answer() {
        let mut f = fixture(1);
        let number = f.core.enqueue(q(b"a")).unwrap();
        assert_eq!(number, 1);
        assert_eq!(sent(&mut f.receiver), [Sent::Query(1, b"a".to_vec())]);
        assert!(f.core.is_busy());
        f.core.answer(ANSWER, 1, q(b"yes")).unwrap();
        assert_eq!(answer_of(f.core.wait(1, None)), q(b"yes"));
        assert!(!f.core.is_busy());
        assert!(sent(&mut f.receiver).is_empty());
    }

    #[test]
    fn an_answer_of_the_wrong_type_is_a_protocol_failure() {
        let f = fixture(1);
        f.core.enqueue(q(b"a")).unwrap();
        let error = f.core.answer(ANSWER + 1, 1, q(b"x")).unwrap_err();
        assert!(error.contains("root.query"), "{error}");
        assert!(matches!(
            fault_of(f.core.wait(1, None)),
            QueryFault::Protocol(message) if message == error
        ));
    }

    #[test]
    fn without_a_client_nothing_is_queued() {
        let mut f = fixture(1);
        f.connected.store(false, Ordering::Release);
        assert_eq!(f.core.enqueue(q(b"a")), Err(QueryFault::NotConnected));
        assert!(!f.core.send(q(b"a")));
        assert!(!f.core.is_busy());
        assert!(sent(&mut f.receiver).is_empty());
    }

    #[test]
    fn a_question_too_large_fails_even_without_a_client() {
        for connected in [true, false] {
            let mut f = fixture(1);
            f.connected.store(connected, Ordering::Release);
            let large = Bytes::from(vec![0; VALUE_MAX_SIZE + 1]);
            assert_eq!(f.core.enqueue(large.clone()), Err(QueryFault::TooLarge));
            assert!(!f.core.send(large));
            assert!(sent(&mut f.receiver).is_empty());
        }
        // The limit itself is fine.
        let f = fixture(1);
        assert!(f.core.send(Bytes::from(vec![0; VALUE_MAX_SIZE])));
    }

    #[test]
    fn questions_of_both_kinds_take_their_turns_in_call_order() {
        let mut f = fixture(1);
        let a = f.core.enqueue(q(b"A")).unwrap();
        assert!(f.core.send(q(b"B")));
        let c = f.core.enqueue(q(b"C")).unwrap();
        assert_eq!(sent(&mut f.receiver), [Sent::Query(a, b"A".to_vec())]);

        f.core.answer(ANSWER, a, q(b"a")).unwrap();
        let b = a + 1;
        assert_eq!(sent(&mut f.receiver), [Sent::Query(b, b"B".to_vec())]);
        // The answer to a sent question is dropped.
        f.core.answer(ANSWER, b, q(b"b")).unwrap();
        assert_eq!(sent(&mut f.receiver), [Sent::Query(c, b"C".to_vec())]);
        f.core.answer(ANSWER, c, q(b"c")).unwrap();
        assert_eq!(answer_of(f.core.wait(a, None)), q(b"a"));
        assert_eq!(answer_of(f.core.wait(c, None)), q(b"c"));
        assert!(f.core.lane.lock().outcomes.is_empty());
    }

    #[test]
    fn a_timeout_while_shown_withdraws_and_sends_the_next() {
        let mut f = fixture(1);
        let a = f.core.enqueue(q(b"A")).unwrap();
        let b = f.core.enqueue(q(b"B")).unwrap();
        let now = Instant::now();
        assert!(f.core.wait(a, Some(now)).is_none());
        assert!(f.core.withdraw(a).is_none());
        assert_eq!(
            sent(&mut f.receiver),
            [
                Sent::Query(a, b"A".to_vec()),
                Sent::Withdraw(a),
                Sent::Query(b, b"B".to_vec()),
            ]
        );
        // A late answer is dropped without a message.
        f.core.answer(ANSWER, a, q(b"late")).unwrap();
        assert!(sent(&mut f.receiver).is_empty());
        assert!(f.core.is_busy());
    }

    #[test]
    fn a_timeout_while_waiting_sends_nothing() {
        let mut f = fixture(1);
        let a = f.core.enqueue(q(b"A")).unwrap();
        let b = f.core.enqueue(q(b"B")).unwrap();
        let c = f.core.enqueue(q(b"C")).unwrap();
        assert!(f.core.withdraw(b).is_none());
        f.core.answer(ANSWER, a, q(b"a")).unwrap();
        assert_eq!(
            sent(&mut f.receiver),
            [Sent::Query(a, b"A".to_vec()), Sent::Query(c, b"C".to_vec())]
        );
    }

    #[test]
    fn a_timeout_waits_until_its_deadline() {
        let f = fixture(1);
        let a = f.core.enqueue(q(b"A")).unwrap();
        let start = Instant::now();
        assert!(
            f.core
                .wait(a, Some(start + Duration::from_millis(50)))
                .is_none()
        );
        assert!(start.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn cancel_withdraws_the_shown_question_and_fails_every_ask() {
        let mut f = fixture(3);
        let a = f.core.enqueue(q(b"A")).unwrap();
        assert!(f.core.send(q(b"B")));
        let c = f.core.enqueue(q(b"C")).unwrap();
        assert!(f.core.send(q(b"D")));
        f.core.cancel();
        assert_eq!(
            sent(&mut f.receiver),
            [Sent::Query(a, b"A".to_vec()), Sent::Withdraw(a)]
        );
        assert_eq!(fault_of(f.core.wait(a, None)), QueryFault::Cancelled);
        assert_eq!(fault_of(f.core.wait(c, None)), QueryFault::Cancelled);
        assert!(!f.core.is_busy());
        assert_eq!(f.core.lane.lock().stored, 0);
        // A cancel with nothing queued sends nothing.
        f.core.cancel();
        assert!(sent(&mut f.receiver).is_empty());
        assert!(f.core.send(q(b"E")));
        assert!(matches!(sent(&mut f.receiver)[..], [Sent::Query(_, _)]));
    }

    #[test]
    fn reset_fails_every_ask_and_sends_nothing() {
        let mut f = fixture(1);
        let a = f.core.enqueue(q(b"A")).unwrap();
        let b = f.core.enqueue(q(b"B")).unwrap();
        assert!(f.core.send(q(b"C")));
        sent(&mut f.receiver);
        f.core.reset();
        assert!(sent(&mut f.receiver).is_empty());
        assert_eq!(fault_of(f.core.wait(a, None)), QueryFault::Disconnected);
        assert_eq!(fault_of(f.core.wait(b, None)), QueryFault::Disconnected);
        assert!(!f.core.lane.lock().open);
        assert!(!f.core.is_busy());

        // With a client connected but not synchronized, a question waits.
        let d = f.core.enqueue(q(b"D")).unwrap();
        assert!(sent(&mut f.receiver).is_empty());
        assert!(f.core.is_busy());
        f.core.open();
        assert_eq!(sent(&mut f.receiver), [Sent::Query(d, b"D".to_vec())]);
    }

    #[test]
    fn the_capacity_counts_only_sent_questions() {
        let f = fixture(1);
        assert!(f.core.send(q(b"A")));
        assert!(!f.core.send(q(b"B")), "shown");
        f.core.enqueue(q(b"C")).unwrap();
        f.core.enqueue(q(b"D")).unwrap();
        assert!(!f.core.send(q(b"E")));

        let f = fixture(1);
        f.core.enqueue(q(b"A")).unwrap();
        assert!(f.core.send(q(b"B")));
        assert!(!f.core.send(q(b"C")), "waiting");

        let f = fixture(3);
        for _ in 0..3 {
            assert!(f.core.send(q(b"A")));
        }
        assert!(!f.core.send(q(b"A")));
    }

    #[test]
    fn every_end_of_a_sent_question_frees_its_place() {
        type End = fn(&QueryCore, u32);
        let ends: [(&str, End); 5] = [
            ("answered", |core, n| {
                core.answer(ANSWER, n, q(b"x")).unwrap()
            }),
            ("too large", |core, n| {
                core.failed(n, QueryFailure::TooLarge, Bytes::new())
                    .unwrap_err();
            }),
            ("protocol", |core, n| {
                let error = core
                    .failed(n, QueryFailure::Protocol, failure_message("bad"))
                    .unwrap_err();
                assert!(
                    error.contains("root.query") && error.contains("bad"),
                    "{error}"
                );
            }),
            ("cancel", |core, _| core.cancel()),
            ("reset", |core, _| {
                core.reset();
                core.open();
            }),
        ];
        for (name, end) in ends {
            let mut f = fixture(1);
            assert!(f.core.send(q(b"A")), "{name}");
            let [Sent::Query(number, _)] = sent(&mut f.receiver)[..] else {
                panic!("{name}: expected the question");
            };
            assert!(!f.core.send(q(b"B")), "{name}");
            end(&f.core, number);
            assert_eq!(f.core.lane.lock().stored, 0, "{name}");
            assert!(f.core.send(q(b"C")), "{name}");
        }
    }

    #[test]
    fn a_failure_of_an_ask_reaches_it() {
        let f = fixture(1);
        let a = f.core.enqueue(q(b"A")).unwrap();
        f.core
            .failed(a, QueryFailure::TooLarge, Bytes::new())
            .unwrap();
        assert_eq!(fault_of(f.core.wait(a, None)), QueryFault::TooLarge);

        let b = f.core.enqueue(q(b"B")).unwrap();
        f.core
            .failed(b, QueryFailure::Protocol, failure_message("cannot decode"))
            .unwrap();
        assert_eq!(
            fault_of(f.core.wait(b, None)),
            QueryFault::Protocol("cannot decode".to_owned())
        );
    }

    /// The server cuts a long message itself, as a client may not.
    #[test]
    fn a_long_failure_message_is_cut() {
        use crate::protocol::MAX_FAILURE_MESSAGE;

        let f = fixture(1);
        let a = f.core.enqueue(q(b"A")).unwrap();
        let long = "x".repeat(10_000);
        f.core
            .failed(a, QueryFailure::Protocol, failure_message(&long))
            .unwrap();
        match fault_of(f.core.wait(a, None)) {
            QueryFault::Protocol(message) => {
                assert_eq!(message.len(), MAX_FAILURE_MESSAGE);
                assert!(message.ends_with("x…"), "{message}");
            }
            other => panic!("expected a protocol failure, got {other:?}"),
        }

        // The error logged for a question of `send()` is bounded too.
        assert!(f.core.send(q(b"B")));
        let number = f.core.lane.lock().shown.as_ref().unwrap().number;
        let logged = f
            .core
            .failed(number, QueryFailure::Protocol, failure_message(&long))
            .unwrap_err();
        assert!(logged.len() < MAX_FAILURE_MESSAGE + 100, "{}", logged.len());
    }

    #[test]
    fn a_late_or_unknown_answer_is_dropped() {
        let mut f = fixture(1);
        let a = f.core.enqueue(q(b"A")).unwrap();
        sent(&mut f.receiver);
        f.core.answer(ANSWER, a + 7, q(b"x")).unwrap();
        f.core
            .failed(a + 7, QueryFailure::Protocol, failure_message("x"))
            .unwrap();
        assert!(sent(&mut f.receiver).is_empty());
        assert!(f.core.is_busy());
        assert!(f.core.lane.lock().outcomes.is_empty());
    }

    #[test]
    fn a_withdrawal_after_the_outcome_returns_it_and_sends_nothing() {
        let mut f = fixture(1);
        let a = f.core.enqueue(q(b"A")).unwrap();
        sent(&mut f.receiver);
        f.core.answer(ANSWER, a, q(b"yes")).unwrap();
        assert_eq!(answer_of(f.core.withdraw(a)), q(b"yes"));
        assert!(sent(&mut f.receiver).is_empty());
    }

    #[test]
    fn question_numbers_skip_zero_when_they_wrap() {
        let mut f = fixture(1);
        f.core.lane.lock().next_number = u32::MAX;
        let last = f.core.enqueue(q(b"A")).unwrap();
        f.core.answer(ANSWER, last, q(b"a")).unwrap();
        let first = f.core.enqueue(q(b"B")).unwrap();
        assert_eq!((last, first), (u32::MAX, 1));
        assert_eq!(
            sent(&mut f.receiver),
            [
                Sent::Query(u32::MAX, b"A".to_vec()),
                Sent::Query(1, b"B".to_vec())
            ]
        );
    }

    /// Runs `race` many times; each run has the question `a` shown and `b`
    /// waiting, and `other` ends `a` from another thread while the asking
    /// thread times out. Exactly one outcome wins each time.
    fn race(other: fn(&QueryCore, u32)) {
        for _ in 0..1000 {
            let mut f = fixture(1);
            let a = f.core.enqueue(q(b"A")).unwrap();
            let b = f.core.enqueue(q(b"B")).unwrap();
            let deadline = Instant::now() + Duration::from_micros(50);
            let core = f.core.clone();
            let thread = std::thread::spawn(move || {
                while Instant::now() < deadline {
                    std::hint::spin_loop();
                }
                other(&core, a);
            });
            let outcome = f
                .core
                .wait(a, Some(deadline))
                .or_else(|| f.core.withdraw(a));
            thread.join().unwrap();
            let messages = sent(&mut f.receiver);
            let withdrawals = messages
                .iter()
                .filter(|sent| matches!(sent, Sent::Withdraw(_)))
                .count();
            let next = messages
                .iter()
                .filter(|sent| matches!(sent, Sent::Query(n, _) if *n == b))
                .count();
            assert!(withdrawals <= 1, "{messages:?}");
            assert!(!f.core.lane.lock().outcomes.contains_key(&a));
            match outcome {
                // The other side won.
                Some(_) => assert_eq!(withdrawals, 0, "{messages:?}"),
                // The timeout won and withdrew the question.
                None => assert_eq!(withdrawals, 1, "{messages:?}"),
            }
            let open = f.core.lane.lock().open;
            assert_eq!(next, usize::from(open), "{messages:?}");
        }
    }

    #[test]
    fn an_answer_racing_a_timeout_has_one_outcome() {
        if crate::test_support::isolated() {
            return;
        }
        race(|core, a| core.answer(ANSWER, a, q(b"x")).unwrap());
    }

    #[test]
    fn an_answer_racing_a_cancel_has_one_outcome() {
        if crate::test_support::isolated() {
            return;
        }
        for _ in 0..1000 {
            let mut f = fixture(1);
            let a = f.core.enqueue(q(b"A")).unwrap();
            let b = f.core.enqueue(q(b"B")).unwrap();
            let core = f.core.clone();
            let thread = std::thread::spawn(move || core.cancel());
            let answered = f.core.answer(ANSWER, a, q(b"x"));
            thread.join().unwrap();
            answered.unwrap();
            let messages = sent(&mut f.receiver);
            let outcome = f.core.wait(a, None);
            match outcome {
                Some(Outcome::Answer(_)) => {
                    // The answer came first: B was sent, then withdrawn.
                    assert_eq!(fault_of(f.core.wait(b, None)), QueryFault::Cancelled);
                    assert_eq!(
                        messages[1..],
                        [Sent::Query(b, b"B".to_vec()), Sent::Withdraw(b)]
                    );
                }
                Some(Outcome::Failed(QueryFault::Cancelled)) => {
                    assert_eq!(fault_of(f.core.wait(b, None)), QueryFault::Cancelled);
                    assert_eq!(messages[1..], [Sent::Withdraw(a)]);
                }
                other => panic!("unexpected outcome {other:?}"),
            }
            assert!(!f.core.is_busy());
        }
    }

    #[test]
    fn an_answer_racing_a_reset_has_one_outcome() {
        if crate::test_support::isolated() {
            return;
        }
        for _ in 0..1000 {
            let mut f = fixture(1);
            let a = f.core.enqueue(q(b"A")).unwrap();
            let b = f.core.enqueue(q(b"B")).unwrap();
            let core = f.core.clone();
            let thread = std::thread::spawn(move || core.reset());
            f.core.answer(ANSWER, a, q(b"x")).unwrap();
            thread.join().unwrap();
            let messages = sent(&mut f.receiver);
            assert!(
                !messages
                    .iter()
                    .any(|sent| matches!(sent, Sent::Withdraw(_))),
                "{messages:?}"
            );
            match f.core.wait(a, None) {
                Some(Outcome::Answer(_)) => {
                    assert_eq!(messages[1..], [Sent::Query(b, b"B".to_vec())]);
                }
                Some(Outcome::Failed(QueryFault::Disconnected)) => {
                    assert_eq!(messages.len(), 1, "{messages:?}");
                }
                other => panic!("unexpected outcome {other:?}"),
            }
            assert_eq!(fault_of(f.core.wait(b, None)), QueryFault::Disconnected);
        }
    }
}
