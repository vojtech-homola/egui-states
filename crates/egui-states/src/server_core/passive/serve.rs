//! The async task of a passive connection on the server's shared passive
//! runtime.
//!
//! All passive connections run as lightweight tasks on one dedicated Tokio
//! runtime separate from the server runtime's workers, so a large number of
//! passive clients never contend with the active client's workers or spawn
//! dozens of OS threads.
//!
//! Each task owns a private `Vec<Cursor>` (one per mirrored state) and serves
//! its connection in turns: every eligible dirty small state, a bounded batch of
//! bulk units, and any pending repaint. Storage locks are tried
//! non-blockingly (`try_read` / `try_lock`), so a contended state waits on its
//! own per-state retry timer without blocking the shared runtime or delaying
//! other states. After a completed turn with no remaining multi-unit work, the
//! task paces briefly ([`PACE`]) so continuous bursts coalesce into smooth
//! periodic updates while the first change after idle goes out immediately.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::protocol::close::Close;
use crate::protocol::{Role, ServerHeader, serialize};
use crate::server_core::net::heartbeat::{
    self, Activity, Heartbeat, next_ping, report_silent, unless_silent,
};
use crate::server_core::net::session::STARVATION_GUARD;
use crate::server_core::net::socket_reader::{ClientMessage, SocketReader};
use crate::server_core::net::transport::{FrameSink, FrameSource, Incoming, Outgoing};
use crate::server_core::passive::{Class, Cursor, Hub, Installed, PassiveConn, Turn, frames};
use crate::server_core::signals::SignalsManager;

/// How long a passive connection that ends between two frames may take to
/// send its close frame before the socket is dropped.
pub(crate) const PASSIVE_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Minimum interval between completed turns during continuous streams (250 Hz).
///
/// After idle, the first update can leave immediately. Subsequent bursts
/// coalesce during this pause. Initial synchronization and pending batches
/// can continue as soon as the viewer has credit.
const PACE: Duration = Duration::from_millis(4);

/// How long a passive task waits before retrying one state whose storage lock
/// was busy. Other states of the same viewer are not delayed.
const RETRY: Duration = Duration::from_millis(5);

/// Bound both latency for small frames and outstanding bulk bytes. A
/// protocol frame larger than the byte window can travel alone. A partial
/// transfer cannot be abandoned, so the writer finishes the current turn
/// before capturing another version.
const WINDOW_FRAMES: usize = 3;
// Three normal 512 KiB chunks must fit *including* their wire headers.
const WINDOW_BYTES: usize = 2 << 20;
const BULK_BATCH_BYTES: usize = 64 << 10;

#[derive(Default)]
struct Window {
    outstanding: Mutex<VecDeque<usize>>,
    available: Notify,
}

impl Window {
    /// Only the writer spends credit. The reader can only return it.
    fn ready(&self, next: usize) -> bool {
        let sent = self.outstanding.lock();
        sent.is_empty()
            || (sent.len() < WINDOW_FRAMES
                && sent.iter().sum::<usize>().saturating_add(next) <= WINDOW_BYTES)
    }

    fn mark(&self, bytes: usize) {
        self.outstanding.lock().push_back(bytes);
    }

    fn acknowledge(&self) -> bool {
        if self.outstanding.lock().pop_front().is_none() {
            return false;
        }
        self.available.notify_one();
        true
    }
}

/// Faults a test injects into a passive task.
#[cfg(test)]
pub(crate) struct Faults {
    /// The task fails to start its runtime/loop.
    pub(crate) fail_runtime: std::sync::atomic::AtomicBool,
    /// The task panics in its first turn.
    pub(crate) panic_first_turn: std::sync::atomic::AtomicBool,
    /// Pauses a connection that ends right after it left the hub, before
    /// its `on_disconnect` is queued.
    pub(crate) leaving: crate::test_support::Pause,
    /// Pauses the task before its first frame, before it looks at its stop
    /// request.
    pub(crate) starting: crate::test_support::Pause,
    /// Set when the task begins to send a frame of messages.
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

/// What a passive task serves.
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

/// Cleans up after a passive task, however it ends, also when it panics:
/// the connection leaves the hub and its `on_disconnect` is queued if its
/// `on_connect` was, as one step for the run loop's admission, then `done`
/// is set.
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

/// Creates the task with its cleanup guard already in place. Shutdown can
/// drop the future before its first poll, even after the run loop has
/// announced the connection.
pub(crate) fn serve_task<K: FrameSink, S: FrameSource>(
    passive: Passive<K, S>,
) -> impl Future<Output = ()> {
    let cleanup = Cleanup {
        conn: passive.conn.clone(),
        hub: passive.hub.clone(),
        signals: passive.signals.clone(),
        #[cfg(test)]
        faults: passive.faults.clone(),
    };
    serve_when_admitted(passive, cleanup)
}

/// Wait for the run loop to queue `on_connect` before serving the viewer.
async fn serve_when_admitted<K: FrameSink, S: FrameSource>(
    passive: Passive<K, S>,
    _cleanup: Cleanup,
) {
    passive.conn.admitted.wait_async().await;
    #[cfg(test)]
    if passive.faults.fail_runtime.load(Ordering::Relaxed) {
        passive.signals.error(format_args!(
            "failed to start the passive task ({}): injected runtime failure",
            passive.conn.info().address()
        ));
        return;
    }
    serve(passive).await;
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

/// Owns the passive connection's sink and heartbeat/send bookkeeping.
struct Writer<'a, K> {
    sink: &'a mut K,
    conn: &'a PassiveConn,
    heartbeat: Option<Heartbeat>,
    activity: &'a Activity,
    signals: &'a SignalsManager,
    keep_alive: Bytes,
    sent_message: bool,
}

impl<K: FrameSink> Writer<'_, K> {
    /// Sends `frame`, raced against the stop request and the heartbeat.
    async fn send(&mut self, frame: Outgoing) -> Sent {
        tokio::select! {
            biased;
            () = self.conn.stop.wait_async() => Sent::Stopped,
            sent = unless_silent(self.sink.send_frame(frame), self.heartbeat, self.activity) => match sent {
                Some(Ok(())) => Sent::Done,
                Some(Err(error)) => {
                    self.signals.warning(format_args!(
                        "sending to the passive client {} failed: {error}",
                        self.conn.info().address()
                    ));
                    Sent::Failed
                }
                None => {
                    if let Some(heartbeat) = self.heartbeat {
                        report_silent(self.signals, heartbeat);
                    }
                    Sent::Failed
                }
            },
        }
    }

    /// Handles a due heartbeat ping, sending a keep-alive message first when
    /// the connection was idle. Returns `true` to keep serving or `false` to
    /// drop.
    async fn ping(&mut self, has_work: bool) -> bool {
        if let Some(heartbeat) = self.heartbeat
            && self.activity.silent_for() >= heartbeat.timeout
        {
            report_silent(self.signals, heartbeat);
            return false;
        }
        if !std::mem::take(&mut self.sent_message) && !has_work {
            let frame = Outgoing::Binary(self.keep_alive.clone());
            match self.send(frame).await {
                Sent::Done => {}
                Sent::Stopped | Sent::Failed => return false,
            }
        }
        matches!(self.send(Outgoing::Ping).await, Sent::Done)
    }
}

/// The first frame of a passive connection: the granted role and, with a
/// heartbeat, its timeout.
fn first_frame(heartbeat: Option<Heartbeat>) -> Result<Bytes, ()> {
    let mut frame = serialize::<_, 32>(&ServerHeader::Role(Role::Passive))?
        .as_slice()
        .to_vec();
    if let Some(heartbeat) = heartbeat {
        let timeout = ServerHeader::Heartbeat(heartbeat.timeout_millis());
        frame.extend_from_slice(serialize::<_, 32>(&timeout)?.as_slice());
    }
    Ok(Bytes::from(frame))
}

/// The reader owns the other half of the socket. Stop it before `Cleanup`
/// announces the disconnect, including when the writer unwinds.
struct ReaderTask(tokio::task::JoinHandle<()>);

impl Drop for ReaderTask {
    fn drop(&mut self) {
        self.0.abort();
    }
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
    let Ok(mark) = serialize::<_, 32>(&ServerHeader::LaneMark) else {
        signals.error("failed to serialize the passive lane mark");
        return;
    };
    let mark = mark.into_bytes();
    let window = Arc::<Window>::default();
    let _reader = ReaderTask(tokio::spawn(read(
        conn.clone(),
        reader,
        signals.clone(),
        window.clone(),
    )));
    let mut greeting = true;
    let mut pending = VecDeque::new();
    let Ok(first) = first_frame(heartbeat) else {
        signals.error("failed to serialize the first frame of a passive client");
        return;
    };
    pending.push_back(first);
    let keep_alive = serialize::<_, 32>(&ServerHeader::KeepAlive)
        .map(|message| message.into_bytes())
        .unwrap_or_default();
    let mut writer = Writer {
        sink: &mut sink,
        conn: &conn,
        heartbeat,
        activity: &activity,
        signals: &signals,
        keep_alive,
        sent_message: true,
    };
    // A ping was sent and no frame since: the next frame goes before the next
    // ping, so a viewer that reads slowly still gets its states.
    let mut pinged = false;
    let mut turns = Turns::default();
    let mut cursors: Vec<Cursor> = hub
        .states()
        .iter()
        .map(|state| Cursor::new(state.kind))
        .collect();
    // Per-state retry deadlines for states whose non-blocking `try_read` was
    // contended. Never delays other states or other passive clients.
    let mut retry_at: Vec<Option<Instant>> = vec![None; cursors.len()];
    // True after a completed turn with no remaining multi-unit work: pause
    // `PACE` before polling again so bursts coalesce.
    let mut pacing = false;
    let mut pings = heartbeat::pings(heartbeat);
    activity.touch();
    #[cfg(test)]
    faults.starting.pause_async().await;

    let ending = loop {
        // Wait before taking storage or advancing any cursor. While stalled,
        // heartbeat and shutdown still run, and updates coalesce in storage.
        if (!pacing || !pending.is_empty())
            && !window.ready(pending.front().map_or(BULK_BATCH_BYTES, Bytes::len))
        {
            tokio::select! {
                biased;
                () = conn.stop.wait_async() => break Ending::Between,
                () = next_ping(&mut pings) => {
                    if !writer.ping(false).await { break Ending::Drop; }
                    pinged = true;
                }
                () = window.available.notified() => {}
            }
            continue;
        }
        let states = hub.states();
        let now = Instant::now();
        let has_eligible =
            |now: Instant| {
                cursors.iter().enumerate().any(|(i, c)| {
                    c.is_dirty(&states[i].slot) && retry_at[i].is_none_or(|t| now >= t)
                }) || conn.has_repaint()
            };
        let next_retry = retry_at
            .iter()
            .enumerate()
            .filter_map(|(i, &t)| t.filter(|_| cursors[i].is_dirty(&states[i].slot)))
            .min();
        let work = !pending.is_empty() || (!pacing && has_eligible(now));

        if !work && !pacing {
            // Register as a waiter BEFORE re-checking state sequence numbers
            // to prevent lost wakeups.
            let notified = hub.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            hub.waiters.store(1, Ordering::SeqCst);
            if conn.stop.is_set() {
                break Ending::Between;
            }
            if has_eligible(Instant::now()) {
                continue;
            }
            let retry_sleep = async {
                match next_retry {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                () = conn.stop.wait_async() => break Ending::Between,
                () = next_ping(&mut pings) => {
                    if !writer.ping(false).await {
                        break Ending::Drop;
                    }
                    pinged = true;
                    continue;
                }
                () = retry_sleep => continue,
                () = &mut notified => continue,
            }
        }

        tokio::select! {
            biased;
            () = conn.stop.wait_async() => break Ending::Between,
            () = next_ping(&mut pings), if !(work && pinged) => {
                if !writer.ping(work).await {
                    break Ending::Drop;
                }
                pinged = true;
                continue;
            }
            () = std::future::ready(()), if work => {}
            () = tokio::time::sleep(PACE), if pacing => {
                pacing = false;
                continue;
            }
        }

        if pending.is_empty() {
            #[cfg(test)]
            if faults.panic_first_turn.load(Ordering::Relaxed) {
                panic!("injected panic in the first turn of a passive task");
            }
            match turns.build(&conn, &hub, &mut cursors, &mut retry_at, Instant::now()) {
                Ok((frames, more_units)) => {
                    #[cfg(any(test, feature = "bench"))]
                    hub.stats
                        .in_flight(frames.iter().map(Bytes::len).sum::<usize>());
                    pacing = !frames.is_empty() && !more_units;
                    pending = frames;
                    if pending.is_empty() {
                        tokio::task::yield_now().await;
                    }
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
        let size = frame.len();
        match writer.send(Outgoing::Binary(frame)).await {
            Sent::Done => (writer.sent_message, pinged) = (true, false),
            Sent::Stopped | Sent::Failed => break Ending::Drop,
        }
        if std::mem::take(&mut greeting) {
            continue;
        }
        // A separate mark preserves shared bulk bytes and never pushes a
        // frame past its message limit.
        if conn.stop.is_set() {
            break Ending::Between;
        }
        window.mark(size);
        if !matches!(
            writer.send(Outgoing::Binary(mark.clone())).await,
            Sent::Done
        ) {
            break Ending::Drop;
        }
    };

    if let Ending::Between = ending {
        let close = conn.take_close();
        let _ = tokio::time::timeout(PASSIVE_CLOSE_TIMEOUT, sink.close(close)).await;
    }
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
    /// Builds the frames of one turn: every eligible dirty small state, a batch
    /// of eligible bulk states, and a pending repaint; returns
    /// `(frames, more_units)`.
    fn build(
        &mut self,
        conn: &PassiveConn,
        hub: &Hub,
        cursors: &mut [Cursor],
        retry_at: &mut [Option<Instant>],
        now: Instant,
    ) -> Result<(VecDeque<Bytes>, bool), ()> {
        let states = hub.states();
        let mut turn = Turn::default();
        let mut more_units = false;

        for (index, state) in states.iter().enumerate() {
            if state.class == Class::Small
                && cursors[index].is_dirty(&state.slot)
                && retry_at[index].is_none_or(|t| now >= t)
            {
                let more = take_one(states, cursors, retry_at, index, now, &mut turn)?;
                more_units |= more;
            }
        }
        // A window of individual tiny keys would make a join take one
        // network round trip per three keys. Batch them up to the message
        // or byte budget, rotating between states. An entire large unit
        // can travel alone and is split into credit-limited frames below.
        let mut bulk_bytes = 0;
        for _ in 0..crate::protocol::MAX_MSG_COUNT {
            let Some(index) = self.next_bulk(states, cursors, retry_at, now) else {
                break;
            };
            let start = turn.messages.len();
            take_one(states, cursors, retry_at, index, now, &mut turn)?;
            bulk_bytes += turn.messages[start..]
                .iter()
                .map(|(m, _)| m.len())
                .sum::<usize>();
            if bulk_bytes >= BULK_BATCH_BYTES
                || turn.messages.len() >= crate::protocol::MAX_MSG_COUNT
            {
                break;
            }
        }
        // Some units (e.g. selecting a cached key for recovery) advance
        // a cursor without emitting a message. The iteration cap can
        // therefore end a batch before either payload limit is reached.
        more_units |= states.iter().enumerate().any(|(i, s)| {
            s.class != Class::Small
                && cursors[i].is_dirty(&s.slot)
                && retry_at[i].is_none_or(|t| now >= t)
        });
        if let Some(duration) = conn.take_repaint()
            && let Ok(update) = serialize::<_, 32>(&ServerHeader::Update(duration))
        {
            turn.messages.push((update.into_bytes(), false));
        }
        #[cfg(any(test, feature = "bench"))]
        hub.stats.snapshots(turn.snapshots);
        Ok((frames::frames(turn.messages), more_units))
    }

    /// The eligible bulk state to take one unit of: on every
    /// `STARVATION_GUARD`-th turn a low-priority one instead of a normal one,
    /// otherwise the next eligible normal one, or a low-priority one when no
    /// normal one is eligible.
    fn next_bulk(
        &mut self,
        states: &[Installed],
        cursors: &[Cursor],
        retry_at: &[Option<Instant>],
        now: Instant,
    ) -> Option<usize> {
        let next = |class: Class, start: usize| {
            (0..states.len())
                .map(|offset| (start + offset) % states.len())
                .find(|&index| {
                    states[index].class == class
                        && cursors[index].is_dirty(&states[index].slot)
                        && retry_at[index].is_none_or(|t| now >= t)
                })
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

/// Takes one unit of `index`, updating `retry_at[index]` if its storage lock
/// was contended without affecting other states. Returns `true` only when
/// unblocked multi-unit work remains for `index`.
fn take_one(
    states: &[Installed],
    cursors: &mut [Cursor],
    retry_at: &mut [Option<Instant>],
    index: usize,
    now: Instant,
    turn: &mut Turn,
) -> Result<bool, ()> {
    let Some(state) = states[index].state() else {
        retry_at[index] = None;
        return Ok(false);
    };
    turn.blocked = false;
    let more = state.take(&states[index].slot, &mut cursors[index], turn)?;
    if turn.blocked {
        // The producer may still be releasing the lock that protected
        // its version mark. Give it one scheduling turn before arming
        // the longer retry. Never retry twice in this batch.
        let delay = if retry_at[index].is_none() {
            Duration::from_nanos(1)
        } else {
            RETRY
        };
        retry_at[index] = Some(now + delay);
        turn.blocked = false;
        Ok(false)
    } else {
        retry_at[index] = None;
        Ok(more)
    }
}

/// Messages the reader handles before yielding to sibling tasks on the shared
/// passive runtime.
const READ_BATCH: u32 = 64;

/// Returns credit for processed frames and forwards error reports.
/// Other client messages are dropped. Ends the connection
/// when the client leaves.
async fn read<S: FrameSource>(
    conn: Arc<PassiveConn>,
    mut reader: SocketReader<PassiveSource<S>>,
    signals: SignalsManager,
    window: Arc<Window>,
) {
    let mut handled = 0u32;
    loop {
        handled += 1;
        if handled == READ_BATCH {
            handled = 0;
            tokio::task::yield_now().await;
        }
        match reader.next().await {
            Ok(ClientMessage::LaneAck) if window.acknowledge() => {}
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

    struct OneFrame(Option<Incoming>);

    impl FrameSource for OneFrame {
        async fn next_frame(&mut self) -> Option<Result<Incoming, String>> {
            match self.0.take() {
                Some(frame) => Some(Ok(frame)),
                None => std::future::pending().await,
            }
        }
    }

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
            let reading = tokio::spawn(read(
                conn.clone(),
                reader,
                SignalsManager::new(),
                Arc::default(),
            ));
            tokio::task::yield_now().await;
            let seen = conn.dropped() + 1;
            assert!(conn.dropped() > 0, "the reader did not run");
            assert!(seen < MESSAGES / 2, "handled {seen} messages at once");
            reading.abort();
        });
    }
}

#[test]
fn credit_is_bounded_by_frames_and_bytes_and_cannot_be_banked() {
    let w = Window::default();
    assert!(!w.acknowledge());
    for _ in 0..WINDOW_FRAMES {
        assert!(w.ready(1));
        w.mark(1);
    }
    assert!(!w.ready(1));
    assert!(w.acknowledge());
    assert!(w.ready(1));
    assert!(!w.ready(WINDOW_BYTES));
    while w.acknowledge() {}
    assert!(w.ready(WINDOW_BYTES + 1));
    w.mark(WINDOW_BYTES + 1);
    assert!(!w.ready(1));
    assert!(w.acknowledge());
    assert!(w.ready(1));
}
