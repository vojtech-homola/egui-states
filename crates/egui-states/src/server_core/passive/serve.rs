//! The thread of a passive connection.
//!
//! Each passive connection has a thread of its own with a current-thread
//! runtime, so a slow viewer never holds up the server runtime's workers,
//! which serve the active client. The socket stays registered with the
//! server runtime's I/O driver, which only delivers its readiness; the
//! frames are built, encrypted and written here.
//!
//! The thread takes the entries of its connection in turns: every small
//! state that is owed, then one unit of a bulk state, then a pending repaint.
//! It sends one frame per iteration of its loop and checks the stop request
//! and the heartbeat before every frame, so a long bulk unit cannot outlast
//! the heartbeat of a viewer that reads.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;

use crate::protocol::close::Close;
use crate::protocol::{Role, ServerHeader, serialize};
use crate::server_core::net::heartbeat::{
    self, Activity, Heartbeat, next_ping, report_silent, unless_silent,
};
use crate::server_core::net::session::STARVATION_GUARD;
use crate::server_core::net::socket_reader::{ClientMessage, SocketReader};
use crate::server_core::net::transport::{FrameSink, FrameSource, Incoming, Outgoing};
use crate::server_core::passive::{Class, Hub, Installed, PassiveConn, Turn, frames};
use crate::server_core::signals::SignalsManager;

/// How long a passive connection that ends between two frames may take to
/// send its close frame before the socket is dropped.
pub(crate) const PASSIVE_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the thread of a passive connection that just had work waits
/// before it looks for more, instead of waiting for a wake-up, when no work
/// is there already.
///
/// During a burst a viewer that keeps up drains its entries between two
/// changes, so without it every change would find the thread waiting and
/// pay for waking it, and the thread would build and write a frame per
/// change. Lingering, the thread is not waiting for the wake-up, so the
/// producers' marks cost no wake, and the changes of the last two
/// milliseconds go out in one turn. Work that is there after a turn, a
/// change that came during the send or more units of a keyed or bulk
/// state, starts the next turn at once: a pause before every turn would
/// slow a keyed snapshot to one key per two milliseconds. A thread whose
/// last turn had no work waits for the wake-up, so the first change after a
/// quiet time goes out at once.
///
/// Two milliseconds, the timer's resolution being one: with one, the
/// active client's bursts with three viewers kept up only in some runs.
const LINGER: Duration = Duration::from_millis(2);

/// How long the thread of a passive connection waits before it tries again
/// a storage lock that was not free.
///
/// Meanwhile its runtime reads the socket, so the thread notices a client
/// that leaves, and sends the pings. A reader of a storage, such as a read
/// callback, can hold it for long, with a producer waiting behind it, and
/// the thread behind that producer.
const RETRY: Duration = Duration::from_millis(5);

/// Faults a test injects into a passive thread.
#[cfg(test)]
pub(crate) struct Faults {
    /// The thread fails to build its runtime.
    pub(crate) fail_runtime: std::sync::atomic::AtomicBool,
    /// The thread panics in its first turn.
    pub(crate) panic_first_turn: std::sync::atomic::AtomicBool,
    /// Pauses a connection that ends right after it left the hub, before
    /// its `on_disconnect` is queued.
    pub(crate) leaving: crate::test_support::Pause,
    /// Pauses the thread before its first frame, before it looks at its
    /// stop request.
    pub(crate) starting: crate::test_support::Pause,
    /// Set when the thread begins to send a frame of messages.
    pub(crate) sending: crate::event::Event,
}

#[cfg(test)]
impl Default for Faults {
    fn default() -> Self {
        Self {
            fail_runtime: Default::default(),
            panic_first_turn: Default::default(),
            leaving: Default::default(),
            starting: Default::default(),
            sending: crate::event::Event::new(),
        }
    }
}

/// The frames a passive client sends.
///
/// A type of its own gives the passive reader its own copy of
/// [`SocketReader::next`]: a second caller of the active reader's copy
/// slows the reading of every message of the active client measurably.
pub(crate) struct PassiveSource<S>(pub(crate) S);

/// The frames sent to a passive client; a type of its own for the same
/// reason as [`PassiveSource`], for the active writer's sends.
pub(crate) struct PassiveSink<K>(pub(crate) K);

impl<K: FrameSink> FrameSink for PassiveSink<K> {
    fn send_frame(&mut self, frame: Outgoing) -> impl Future<Output = Result<(), String>> + Send {
        self.0.send_frame(frame)
    }

    fn close(&mut self, close: Option<Close>) -> impl Future<Output = ()> + Send {
        self.0.close(close)
    }
}

impl<S: FrameSource> FrameSource for PassiveSource<S> {
    fn next_frame(&mut self) -> impl Future<Output = Option<Result<Incoming, String>>> + Send {
        self.0.next_frame()
    }
}

/// What a passive thread serves.
pub(crate) struct Passive<K, S> {
    pub(crate) conn: Arc<PassiveConn>,
    pub(crate) hub: Arc<Hub>,
    pub(crate) sink: PassiveSink<K>,
    pub(crate) reader: SocketReader<PassiveSource<S>>,
    pub(crate) heartbeat: Option<Heartbeat>,
    pub(crate) signals: SignalsManager,
    #[cfg(test)]
    pub(crate) faults: Arc<Faults>,
}

/// Cleans up after a passive thread, however it ends, also when it
/// panics: the connection leaves the hub and its `on_disconnect` is queued
/// if its `on_connect` was, as one step for the run loop's admission, then
/// `done` is set.
///
/// A client admitted into the room this connection leaves gets its
/// `on_connect` queued only after this `on_disconnect`, so the callbacks
/// never show more passive clients than the server admits.
struct Cleanup {
    conn: Arc<PassiveConn>,
    hub: Arc<Hub>,
    signals: SignalsManager,
    #[cfg(test)]
    faults: Arc<Faults>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let announced = self.conn.announced.load(Ordering::Acquire);
        self.hub.leave_then(&self.conn, || {
            #[cfg(test)]
            self.faults.leaving.pause();
            if announced {
                self.signals.on_disconnect(self.conn.info());
            }
        });
        let reports = self.conn.dropped_reports();
        if reports > 0 {
            self.signals.warning(format_args!(
                "dropped error reports of the passive client {}: {reports} in all",
                self.conn.info().address()
            ));
        }
        let dropped = self.conn.dropped();
        if dropped > 0 {
            self.signals.warning(format_args!(
                "dropped {dropped} more messages a passive client may not send from the passive client {}",
                self.conn.info().address()
            ));
        }
        if announced {
            self.signals.info(format_args!(
                "passive client disconnected ({})",
                self.conn.info().address()
            ));
        }
        self.conn.done.set();
    }
}

/// The body of a passive connection's thread.
///
/// It waits until the run loop has queued the connection's `on_connect`, so
/// its `on_disconnect` always comes after it.
pub(crate) fn run<K: FrameSink, S: FrameSource>(passive: Passive<K, S>) {
    passive.conn.admitted.wait();
    let _cleanup = Cleanup {
        conn: passive.conn.clone(),
        hub: passive.hub.clone(),
        signals: passive.signals.clone(),
        #[cfg(test)]
        faults: passive.faults.clone(),
    };
    // A connection stopped before its thread ran still gets its close
    // frame: `serve` checks the stop request before its first frame.
    #[cfg(test)]
    let runtime = match passive.faults.fail_runtime.load(Ordering::Relaxed) {
        true => Err(std::io::Error::other("injected runtime failure")),
        false => tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build(),
    };
    #[cfg(not(test))]
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build();
    match runtime {
        Ok(runtime) => runtime.block_on(serve(passive)),
        Err(error) => passive.signals.error(format_args!(
            "failed to start the thread of a passive client ({}): {error}",
            passive.conn.info().address()
        )),
    }
}

/// How the writing of a passive connection ended.
enum Ending {
    /// Between two frames: the close frame can follow.
    Between,
    /// During a send, or the socket failed: the socket is dropped, since a
    /// close would first flush a partial frame onto it.
    Drop,
}

/// What became of one send.
enum Sent {
    Done,
    Stopped,
    Failed,
}

/// Sends `frame`, raced against the stop request and the heartbeat.
async fn send<K: FrameSink>(
    sink: &mut K,
    frame: Outgoing,
    conn: &PassiveConn,
    heartbeat: Option<Heartbeat>,
    activity: &Activity,
    signals: &SignalsManager,
) -> Sent {
    tokio::select! {
        biased;
        () = conn.stop.wait_async() => Sent::Stopped,
        sent = unless_silent(sink.send_frame(frame), heartbeat, activity) => match sent {
            Some(Ok(())) => Sent::Done,
            Some(Err(error)) => {
                signals.warning(format_args!(
                    "sending to the passive client {} failed: {error}",
                    conn.info().address()
                ));
                Sent::Failed
            }
            None => {
                if let Some(heartbeat) = heartbeat {
                    report_silent(signals, heartbeat);
                }
                Sent::Failed
            }
        },
    }
}

/// The first frame of a passive connection: the granted role and, with a
/// heartbeat, its timeout.
fn first_frame(heartbeat: Option<Heartbeat>) -> Result<Bytes, ()> {
    let mut frame = serialize::<_, 32>(&ServerHeader::Role(Role::Passive))?
        .into_bytes()
        .to_vec();
    if let Some(heartbeat) = heartbeat {
        let timeout = ServerHeader::Heartbeat(heartbeat.timeout_millis());
        frame.extend_from_slice(&serialize::<_, 32>(&timeout)?.into_bytes());
    }
    Ok(Bytes::from(frame))
}

async fn serve<K: FrameSink, S: FrameSource>(passive: Passive<K, S>) {
    let Passive {
        conn,
        hub,
        mut sink,
        reader,
        heartbeat,
        signals,
        #[cfg(test)]
        faults,
    } = passive;
    let activity = reader.activity();
    let reading = tokio::spawn(read(conn.clone(), reader, signals.clone()));
    let mut pending = VecDeque::new();
    let Ok(first) = first_frame(heartbeat) else {
        signals.error("failed to serialize the first frame of a passive client");
        reading.abort();
        return;
    };
    pending.push_back(first);
    let keep_alive = serialize::<_, 32>(&ServerHeader::KeepAlive)
        .map(|message| message.into_bytes())
        .unwrap_or_default();
    let mut sent_message = true;
    // A ping was sent and no frame since: the next frame goes before the
    // next ping, so a viewer that reads slowly still gets its states.
    let mut pinged = false;
    let mut turns = Turns::default();
    // The last turn had work: look again after `LINGER` before waiting for
    // a wake-up.
    let mut linger = false;
    // A storage lock was not free in the last turn: the next turn comes
    // after `RETRY`, not at once.
    let mut blocked = false;
    let mut pings = heartbeat::pings(heartbeat);
    activity.touch();
    #[cfg(test)]
    faults.starting.pause_async().await;

    let ending = loop {
        // What can be sent now: a pending frame, or a turn, unless the last
        // one waits for a storage lock.
        let work = !pending.is_empty() || (!blocked && (conn.any_dirty() || conn.has_repaint()));
        // The stop request and a due ping go first, before every frame; a
        // ping waits for one frame after the previous ping when there is
        // work, and the heartbeat watches every send meanwhile. The wake-up
        // only ends a wait for work; after a turn with work the thread
        // lingers instead (`LINGER`), and after a turn that found a storage
        // lock taken it waits `RETRY`, raced against the same stop and ping.
        tokio::select! {
            biased;
            () = conn.stop.wait_async() => break Ending::Between,
            () = next_ping(&mut pings), if !(work && pinged) => {
                if let Some(heartbeat) = heartbeat
                    && activity.silent_for() >= heartbeat.timeout
                {
                    report_silent(&signals, heartbeat);
                    break Ending::Drop;
                }
                // A frame of work tells the client the server is there; an
                // idle connection gets a keep-alive message.
                if !std::mem::take(&mut sent_message) && !work {
                    let frame = Outgoing::Binary(keep_alive.clone());
                    match send(&mut sink, frame, &conn, heartbeat, &activity, &signals).await {
                        Sent::Done => {}
                        Sent::Stopped | Sent::Failed => break Ending::Drop,
                    }
                }
                match send(&mut sink, Outgoing::Ping, &conn, heartbeat, &activity, &signals).await {
                    Sent::Done => {
                        pinged = true;
                        continue;
                    }
                    Sent::Stopped | Sent::Failed => break Ending::Drop,
                }
            }
            () = std::future::ready(()), if work => {}
            () = tokio::time::sleep(RETRY), if blocked => {
                (blocked, linger) = (false, false);
                continue;
            }
            () = tokio::time::sleep(LINGER), if linger && !blocked => {
                linger = false;
                continue;
            }
            () = conn.woken(), if !linger && !blocked => continue,
        }

        if pending.is_empty() {
            #[cfg(test)]
            if faults.panic_first_turn.load(Ordering::Relaxed) {
                panic!("injected panic in the first turn of a passive thread");
            }
            match turns.build(&conn, &hub) {
                Ok((frames, waits)) => {
                    #[cfg(any(test, feature = "bench"))]
                    hub.stats
                        .in_flight(frames.iter().map(Bytes::len).sum::<usize>());
                    linger = !frames.is_empty();
                    blocked = waits;
                    pending = frames;
                }
                Err(()) => {
                    signals.error(format_args!(
                        "failed to build the messages of the passive client {}",
                        conn.info().address()
                    ));
                    break Ending::Between;
                }
            }
            continue;
        }
        let Some(frame) = pending.pop_front() else {
            continue;
        };
        #[cfg(test)]
        faults.sending.set();
        match send(
            &mut sink,
            Outgoing::Binary(frame),
            &conn,
            heartbeat,
            &activity,
            &signals,
        )
        .await
        {
            Sent::Done => (sent_message, pinged) = (true, false),
            Sent::Stopped | Sent::Failed => break Ending::Drop,
        }
    };

    if let Ending::Between = ending {
        let close = conn.take_close();
        let _ = tokio::time::timeout(PASSIVE_CLOSE_TIMEOUT, sink.close(close)).await;
    }
    reading.abort();
}

/// Where the bulk turns of a passive connection stand.
#[derive(Default)]
struct Turns {
    /// The number of bulk turns taken.
    bulk_turns: usize,
    /// Where the search for the next bulk state starts.
    bulk: usize,
    /// Where the search for the next low-priority bulk state starts.
    low: usize,
}

impl Turns {
    /// Builds the frames of one turn: every owed small state, one unit of
    /// one bulk state, and a pending repaint; and whether a state stayed
    /// owed because its storage lock was not free.
    fn build(&mut self, conn: &PassiveConn, hub: &Hub) -> Result<(VecDeque<Bytes>, bool), ()> {
        let states = hub.states();
        let mut turn = Turn::default();
        for (index, state) in states.iter().enumerate() {
            if state.class == Class::Small {
                take(conn, states, index, &mut turn)?;
            }
        }
        if let Some(index) = self.next_bulk(conn, states) {
            take(conn, states, index, &mut turn)?;
        }
        if let Some(duration) = conn.take_repaint()
            && let Ok(update) = serialize::<_, 32>(&ServerHeader::Update(duration))
        {
            turn.messages.push((update.into_bytes(), false));
        }
        #[cfg(any(test, feature = "bench"))]
        hub.stats.snapshots(turn.snapshots);
        Ok((frames::frames(turn.messages), turn.blocked))
    }

    /// The bulk state to take one unit of: on every `STARVATION_GUARD`-th
    /// turn a low-priority one instead of a normal one, otherwise the next
    /// owed normal one, or a low-priority one when no normal one is owed.
    fn next_bulk(&mut self, conn: &PassiveConn, states: &[Installed]) -> Option<usize> {
        let next = |class: Class, start: usize| {
            (0..states.len())
                .map(|offset| (start + offset) % states.len())
                .find(|&index| states[index].class == class && conn.is_dirty(index))
        };
        self.bulk_turns += 1;
        if self.bulk_turns.is_multiple_of(STARVATION_GUARD)
            && let Some(index) = next(Class::LowBulk, self.low)
        {
            self.low = index + 1;
            return Some(index);
        }
        if let Some(index) = next(Class::Bulk, self.bulk) {
            self.bulk = index + 1;
            return Some(index);
        }
        let index = next(Class::LowBulk, self.low)?;
        self.low = index + 1;
        Some(index)
    }
}

/// Takes one unit of the state at `index` if it is owed, and leaves its
/// dirty bit set when more is owed.
fn take(conn: &PassiveConn, states: &[Installed], index: usize, turn: &mut Turn) -> Result<(), ()> {
    if !conn.clear_dirty(index) {
        return Ok(());
    }
    // A state is gone only with its server, which stops this thread.
    let Some(state) = states[index].state() else {
        return Ok(());
    };
    let more = state.take(conn.entry(index), turn)?;
    if more {
        conn.set_dirty(index);
    }
    Ok(())
}

/// Messages the reader handles before it lets the writer and the heartbeat
/// of its thread run: the messages of a frame already read come without a
/// wait, and one frame can hold millions of small ones.
const READ_BATCH: u32 = 64;

/// Reads what a passive client sends: its error reports reach the
/// client-message callbacks, everything else is dropped. Ends the
/// connection when the client leaves.
async fn read<S: FrameSource>(
    conn: Arc<PassiveConn>,
    mut reader: SocketReader<PassiveSource<S>>,
    signals: SignalsManager,
) {
    let mut handled = 0u32;
    loop {
        handled += 1;
        if handled == READ_BATCH {
            handled = 0;
            tokio::task::yield_now().await;
        }
        match reader.next().await {
            Ok(ClientMessage::Message(data)) => report(&conn, &signals, &data),
            Ok(message) => dropped(&conn, &signals, &message),
            Err(error) => {
                if let Some(error) = error {
                    signals.debug(format_args!(
                        "the passive client {} left: {error}",
                        conn.info().address()
                    ));
                }
                break;
            }
        }
    }
    conn.stop.set();
}

/// Passes an error report of a passive client to the client-message
/// callbacks, or to the log without one, unless too many of the client's
/// reports, or of all passive clients', wait there already: then it is
/// dropped, the first time with a warning, and counted; the count is
/// logged when the connection ends. A report keeps a copy of its own
/// bytes, not the frame they came in.
fn report(conn: &PassiveConn, signals: &SignalsManager, data: &Bytes) {
    match conn.reserve_report(data.len()) {
        Ok(hold) => {
            let data = Bytes::copy_from_slice(data);
            signals.client_message_held(conn.info(), data, Some(hold));
        }
        Err(true) => signals.warning(format_args!(
            "dropped an error report of the passive client {}: too many reports of it or of \
             all passive clients are still waiting for a callback or the log; later ones are \
             counted",
            conn.info().address()
        )),
        Err(false) => {}
    }
}

/// Reports a message a passive client must not send: the first of each
/// kind on a connection as a warning. Later ones are only counted and
/// reported once, when the connection ends: one frame can hold millions of
/// small messages, and a log record each would flood the log and the
/// queue of its consumer.
fn dropped(conn: &PassiveConn, signals: &SignalsManager, message: &ClientMessage) {
    let (kind, name) = match message {
        ClientMessage::Value(..) => (0, "a value change"),
        ClientMessage::Signal(..) => (1, "a signal"),
        ClientMessage::Ack(_) | ClientMessage::AckKey(..) => (2, "an acknowledgement"),
        ClientMessage::LaneAck => (3, "a lane acknowledgement"),
        ClientMessage::Request(..) | ClientMessage::RequestCancel(..) => (4, "a request"),
        ClientMessage::QueryAnswer(..) | ClientMessage::QueryFailed(..) => {
            (5, "an answer to a question")
        }
        ClientMessage::Transfer(..) => (6, "a file transfer frame"),
        ClientMessage::Handshake(..) | ClientMessage::Join(..) => (7, "a handshake"),
        ClientMessage::Message(_) => return,
    };
    if conn.first_dropped(kind) {
        signals.warning(format_args!(
            "dropped {name} from the passive client {}; later ones are counted",
            conn.info().address()
        ));
    }
}

#[cfg(test)]
mod read_tests {
    use super::*;
    use crate::protocol::ClientHeader;
    use crate::server_core::admission::ClientInfo;

    /// A client that sent one frame and then stays silent.
    struct OneFrame(Option<Incoming>);

    impl FrameSource for OneFrame {
        async fn next_frame(&mut self) -> Option<Result<Incoming, String>> {
            match self.0.take() {
                Some(frame) => Some(Ok(frame)),
                None => std::future::pending().await,
            }
        }
    }

    /// The reader lets the other tasks of its thread run while it works
    /// through a frame of many messages.
    #[test]
    fn the_reader_yields_inside_a_frame() {
        const MESSAGES: u64 = 10_000;
        let mut frame = Vec::new();
        for _ in 0..MESSAGES {
            frame.extend(postcard::to_stdvec(&ClientHeader::Ack(1)).unwrap());
        }
        let info = ClientInfo::new(1, "memory".into(), Role::Passive, String::new());
        let conn = Hub::new().join(info);
        let reader = SocketReader::new(PassiveSource(OneFrame(Some(Incoming::Binary(
            frame.into(),
        )))));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let reading = tokio::spawn(read(conn.clone(), reader, SignalsManager::new()));
            tokio::task::yield_now().await;
            // The first acknowledgement is warned about, the later ones
            // counted.
            let seen = conn.dropped() + 1;
            assert!(conn.dropped() > 0, "the reader did not run");
            assert!(seen < MESSAGES / 2, "handled {seen} messages at once");
            reading.abort();
        });
    }
}
