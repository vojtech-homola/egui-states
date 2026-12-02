use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use bytes::Bytes;
use futures_util::FutureExt;
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{Notify, OwnedMutexGuard};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, timeout_at};

use crate::PROTOCOL_VERSION;
use crate::event::Event;
use crate::file_transfer::engine::Engine;
use crate::protocol::close::{self, Close};
use crate::protocol::request::RequestFailure;
use crate::protocol::{
    FRAME_FLUSH_SIZE, FastVec, MAX_DESCRIPTION, MAX_MSG_COUNT, Role, ServerHeader, serialize,
};
use crate::server_core::admission::{ClientInfo, ClientPolicy, Request};
use crate::server_core::http::origin::OriginPolicy;
use crate::server_core::http::web::{WebSite, WebSlot};
use crate::server_core::net::heartbeat::{
    self, Activity, Heartbeat, next_ping, report_silent, unless_silent,
};
use crate::server_core::net::sender::{LaneReceiver, MessageReceiver, MessageSender, SenderData};
use crate::server_core::net::socket_reader::{ClientMessage, SocketReader, Watched};
use crate::server_core::net::transport::{
    FrameSink, FrameSource, Listener, Opened, Outgoing, Served,
};
use crate::server_core::passive::serve::{self, Passive};
use crate::server_core::passive::{Hub, PassiveConn};
use crate::server_core::server::ServerStatesList;
use crate::server_core::signals::{ON_CONNECT_REQUEST_ID, SignalsManager};

enum ChannelHolder {
    Transfer(JoinHandle<MessageReceiver>),
    Rx(MessageReceiver),
}

#[derive(Clone)]
pub(crate) struct Handshake {
    pub version: Option<u64>,
    pub token: Option<String>,
    /// Browser pages allowed to open the WebSocket.
    pub origins: Arc<OriginPolicy>,
}

/// Bounds how long a new connection may take to send its request head and
/// complete the WebSocket and protocol handshakes.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounds the connections that are handshaking or receiving the web page at
/// once. Further connections wait in the operating system's accept queue until
/// one finishes, which caps the memory and file descriptors that unauthenticated
/// peers can hold. Browsers open about six connections per host.
pub(crate) const MAX_PENDING_CONNECTIONS: usize = 32;

/// Pause after a failed accept. Errors such as running out of file descriptors
/// repeat until a connection closes, so retrying at once would spin.
const ACCEPT_ERROR_DELAY: Duration = Duration::from_millis(100);

/// A connection that passed the protocol handshake and may replace the
/// current client.
struct ClientReady<L: Listener> {
    socket_tx: L::Sink,
    socket_reader: SocketReader<L::Source>,
    peer_addr: String,
    /// The role the client asked for.
    role: Role,
    /// The client's description of itself; empty when it gave none.
    description: String,
    /// Whether the connect-request callback accepted it, which overrides the
    /// client policy.
    approved: bool,
    /// Holds back the next connect request until this client is served, so
    /// each request is decided against the connection it will replace.
    _turn: Option<OwnedMutexGuard<()>>,
}

/// How the connect-request callback decides on new clients.
#[derive(Clone)]
struct Admission {
    /// How long the callback may take, counted from the passed handshake.
    timeout: Duration,
    /// Taken by the request being decided: requests are decided one at a
    /// time.
    turn: Arc<tokio::sync::Mutex<()>>,
}

/// What a new connection came to.
enum Accepted<L: Listener> {
    /// It passed the handshake.
    Client(ClientReady<L>),
    /// It claimed a browser download, whose data is still to be streamed.
    Download(Pin<Box<dyn Future<Output = ()> + Send>>),
    /// It was answered or refused.
    Nothing,
}

/// Why the server ends the current connection, set before it clears
/// `connected`. The writer sends it in its close frame.
pub(crate) type CloseSlot = Arc<Mutex<Option<Close>>>;

/// The connected client. The run loop writes it right before `connected`
/// turns `true`, and the connection's end clears it right after `connected`
/// turned `false`, so it holds the client whenever `connected` is `true`.
pub(crate) type Seat = Arc<Mutex<Option<ClientInfo>>>;

/// The connected clients: the client in `seat` while `connected` is `true`,
/// so the list agrees with `connected` at every moment.
pub(crate) fn seated(seat: &Seat, connected: &AtomicBool) -> Vec<ClientInfo> {
    let seat = seat.lock();
    match seat.as_ref() {
        Some(client) if connected.load(Ordering::Acquire) => vec![client.clone()],
        _ => Vec::new(),
    }
}

/// Bounds how long sending a close frame to a refused client may take, so a
/// client that does not read cannot hold its task.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// What the run loop shares with the tasks of each connection.
#[derive(Clone)]
pub(crate) struct Session {
    pub(crate) sender: MessageSender,
    pub(crate) connected: Arc<AtomicBool>,
    /// Why the server ends the current connection.
    pub(crate) close: CloseSlot,
    /// The connected client.
    pub(crate) seat: Seat,
    /// What happens to a client that connects while another is connected.
    pub(crate) policy: ClientPolicy,
    /// How long the connect-request callback may take to decide.
    pub(crate) request_timeout: Duration,
    pub(crate) values: ServerStatesList,
    pub(crate) signals: SignalsManager,
    pub(crate) heartbeat: Option<Heartbeat>,
    /// The engine of the file transfer endpoints.
    pub(crate) transfers: Engine,
    /// Whether any state uses the low-priority lane.
    pub(crate) low_priority: bool,
    /// The passive connections; `None` when the server admits none.
    pub(crate) passives: Option<Arc<Hub>>,
    /// How many passive clients the server admits.
    pub(crate) max_passive: usize,
    /// Faults a test injects.
    #[cfg(test)]
    pub(crate) faults: Arc<SessionFaults>,
}

/// Faults a test injects into the run loop and the passive threads.
#[cfg(test)]
pub(crate) struct SessionFaults {
    /// Faults of the passive threads.
    pub(crate) passive: Arc<serve::Faults>,
    /// Starting the thread of a passive client fails.
    pub(crate) fail_spawn: AtomicBool,
    /// The run loop holds the next passive client before it admits it: it
    /// sets `held` and waits for `release`.
    pub(crate) hold: AtomicBool,
    pub(crate) held: Event,
    pub(crate) release: Event,
    /// Pauses the admission of an active client right after it cleared the
    /// queue of the previous connection.
    pub(crate) cleared: crate::server_core::passive::GapHook,
    /// Pauses the run loop once it admits no more clients, before it closes
    /// the passive clients admitted during the stop.
    pub(crate) stopping: crate::test_support::Pause,
}

#[cfg(test)]
impl Default for SessionFaults {
    fn default() -> Self {
        Self {
            passive: Arc::default(),
            fail_spawn: AtomicBool::new(false),
            hold: AtomicBool::new(false),
            held: Event::new(),
            release: Event::new(),
            cleared: Default::default(),
            stopping: Default::default(),
        }
    }
}

/// The thread of a passive connection.
///
/// Only the connection's `done` is kept, not the connection: what a viewer
/// that left was still owed is freed when its thread ends, not when the run
/// loop next wakes up.
type PassiveThread = (Event, std::thread::JoinHandle<()>);

/// Where a client that passed its handshake goes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Placement {
    Active,
    Passive,
    Refuse(Close),
}

/// Where a client that asks for `asked` goes; `approved` when the
/// connect-request callback accepted it, `seat_taken` when an active client
/// is connected, with `passives` of at most `max_passive` passive clients
/// connected.
///
/// Approval means "accepted in the role asked for": it replaces a connected
/// active client, but does not lift the limit of passive clients.
pub(crate) fn place(
    asked: Role,
    approved: bool,
    policy: ClientPolicy,
    seat_taken: bool,
    passives: usize,
    max_passive: usize,
) -> Placement {
    let passive = || match passives >= max_passive {
        true => Placement::Refuse(Close::new(
            close::FULL,
            "refused a passive client: the server admits no more passive clients",
        )),
        false => Placement::Passive,
    };
    match asked {
        Role::Passive => passive(),
        Role::Active if !seat_taken || approved => Placement::Active,
        Role::Active => match policy {
            ClientPolicy::Replace => Placement::Active,
            ClientPolicy::Reject => Placement::Refuse(Close::new(
                close::BUSY,
                "refused a client: another client is connected",
            )),
            ClientPolicy::Passive => passive(),
        },
    }
}

/// Undoes an admission the run loop did not finish: the thread of the
/// passive connection then ends at once, without queuing a callback.
struct AdmitGuard(Option<Arc<PassiveConn>>);

impl Drop for AdmitGuard {
    fn drop(&mut self) {
        if let Some(conn) = self.0.take() {
            conn.stop.set();
            conn.admitted.set();
        }
    }
}

/// Admits a passive client: registers its connection, starts its thread,
/// and queues its `on_connect`, in the order the run loop admits clients.
#[allow(clippy::too_many_arguments)]
fn admit_passive<L: Listener>(
    hub: &Arc<Hub>,
    client: ClientInfo,
    socket_tx: L::Sink,
    socket_reader: SocketReader<L::Source>,
    session: &Session,
    pending: &mut JoinSet<Accepted<L>>,
    threads: &mut Vec<PassiveThread>,
) {
    let conn = hub.join(client.clone());
    let passive = Passive {
        conn: conn.clone(),
        hub: hub.clone(),
        sink: serve::PassiveSink(socket_tx),
        reader: socket_reader.map_source(serve::PassiveSource),
        heartbeat: session.heartbeat,
        signals: session.signals.clone(),
        #[cfg(test)]
        faults: session.faults.passive.clone(),
    };
    // Given back when the thread cannot start, so the client is told why.
    let slot = Arc::new(Mutex::new(Some(passive)));
    let thread_slot = slot.clone();
    #[cfg(test)]
    let spawned = match session.faults.fail_spawn.load(Ordering::Relaxed) {
        true => Err(std::io::Error::other("injected spawn failure")),
        false => spawn_passive(thread_slot),
    };
    #[cfg(not(test))]
    let spawned = spawn_passive(thread_slot);
    let handle = match spawned {
        Ok(handle) => handle,
        Err(error) => {
            hub.leave(&conn);
            session.signals.error(format_args!(
                "failed to start the thread of a passive client ({}): {error}",
                client.address()
            ));
            if let Some(passive) = slot.lock().take() {
                let close = Close::new(
                    close::CLOSED_BY_SERVER,
                    "the server could not serve the client",
                );
                close_unread(pending, passive.sink.0, close);
            }
            return;
        }
    };
    let mut guard = AdmitGuard(Some(conn.clone()));
    session.signals.info(format_args!(
        "passive client connected ({})",
        client.address()
    ));
    session.signals.on_connect(&client);
    conn.announced.store(true, Ordering::Release);
    threads.push((conn.done.clone(), handle));
    guard.0 = None;
    conn.admitted.set();
}

/// Starts the thread of the passive connection in `slot`.
fn spawn_passive<K: FrameSink, S: FrameSource>(
    slot: Arc<Mutex<Option<Passive<K, S>>>>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("StatesPassive".to_string())
        .spawn(move || {
            let passive = slot.lock().take();
            if let Some(passive) = passive {
                serve::run(passive);
            }
        })
}

/// Joins the threads of passive connections that have ended.
fn join_ended(threads: &mut Vec<PassiveThread>, signals: &SignalsManager) {
    let mut index = 0;
    while index < threads.len() {
        if threads[index].1.is_finished() {
            let (_, handle) = threads.swap_remove(index);
            report_join(handle, signals);
        } else {
            index += 1;
        }
    }
}

/// Joins the thread of a passive connection; a thread that panicked has
/// already cleaned up after itself and is reported.
pub(crate) fn report_join(handle: std::thread::JoinHandle<()>, signals: &SignalsManager) {
    if let Err(panic) = handle.join() {
        let message = panic
            .downcast_ref::<&str>()
            .map(|text| text.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        signals.error(format_args!(
            "the thread of a passive client panicked: {message}"
        ));
    }
}

/// The file data lane of one connection.
struct DataLane {
    /// Chunks the engine's pump has prepared.
    chunks: mpsc::Receiver<Vec<u8>>,
    /// The connection's generation in the engine.
    generation: u64,
    pump: JoinHandle<()>,
    /// Writes received files.
    sinks: JoinHandle<()>,
    /// Expires the tickets of browser downloads the browser did not fetch.
    tickets: JoinHandle<()>,
}

pub(crate) async fn run<L: Listener>(
    mut listener: L,
    rx: MessageReceiver,
    stop_event: Event,
    handshake: Handshake,
    web: WebSlot,
    session: Session,
) -> (MessageReceiver, Vec<std::thread::JoinHandle<()>>) {
    let Session {
        sender,
        connected,
        close: close_slot,
        seat,
        policy,
        request_timeout,
        values,
        signals,
        heartbeat,
        transfers,
        low_priority,
        passives,
        max_passive,
        ..
    } = session.clone();
    // The threads of the passive connections, until they have ended.
    let mut threads: Vec<PassiveThread> = Vec::new();
    let admission = Admission {
        timeout: request_timeout,
        turn: Arc::default(),
    };
    let mut holder = ChannelHolder::Rx(rx);
    // Connections still handshaking or receiving the web page. They run
    // concurrently so an idle connection cannot hold up the others; dropping
    // the set on shutdown aborts them. At most `MAX_PENDING_CONNECTIONS` run at
    // once.
    let mut pending: JoinSet<Accepted<L>> = JoinSet::new();
    // Browser downloads that are streaming. A stream takes as long as the
    // browser does, so it leaves the pending connections once it has claimed
    // its transfer; each transfer has one stream at a time. Dropping the set
    // on shutdown aborts them.
    let mut downloads: JoinSet<()> = JoinSet::new();

    loop {
        join_ended(&mut threads, &signals);
        // check for stop event, a finished handshake or incoming connection
        let client = tokio::select! {
            biased;
            _ = stop_event.wait_clear_async() => {
                break;
            }
            Some(result) = pending.join_next(), if !pending.is_empty() => {
                match result {
                    Ok(Accepted::Client(client)) => client,
                    Ok(Accepted::Download(streaming)) => {
                        downloads.spawn(streaming);
                        continue;
                    }
                    Ok(Accepted::Nothing) => continue,
                    Err(e) => {
                        if e.is_panic() {
                            signals.error("connection task panicked");
                        }
                        continue;
                    }
                }
            }
            Some(result) = downloads.join_next(), if !downloads.is_empty() => {
                if result.is_err_and(|e| e.is_panic()) {
                    signals.error("download task panicked");
                }
                continue;
            }
            s = listener.accept(), if pending.len() < MAX_PENDING_CONNECTIONS => {
                match s {
                    Ok(connection) => {
                        let site = web.read().clone();
                        pending.spawn(accept_client::<L>(
                            connection,
                            site,
                            handshake.clone(),
                            admission.clone(),
                            signals.clone(),
                            transfers.clone(),
                        ));
                    }
                    Err(e) => {
                        signals.error(e);
                        tokio::time::sleep(ACCEPT_ERROR_DELAY).await;
                    }
                }
                continue;
            }
        };

        let ClientReady {
            socket_tx,
            socket_reader,
            peer_addr,
            role,
            description,
            approved,
            _turn,
        } = client;

        // The authoritative decision: only the run loop admits clients, so
        // no other connection is published between it and the admission,
        // and passive clients only ever leave meanwhile, which frees room.
        let placement = place(
            role,
            approved,
            policy,
            connected.load(Ordering::Acquire),
            passives.as_ref().map_or(0, |hub| hub.count()),
            max_passive,
        );
        match (placement, &passives) {
            (Placement::Active, _) => {}
            (Placement::Passive, Some(hub)) => {
                #[cfg(test)]
                if session.faults.hold.swap(false, Ordering::AcqRel) {
                    session.faults.held.set();
                    session.faults.release.wait_async().await;
                }
                let client = ClientInfo::new(
                    ClientInfo::next_serial(),
                    peer_addr,
                    Role::Passive,
                    description,
                );
                admit_passive::<L>(
                    hub,
                    client,
                    socket_tx,
                    socket_reader,
                    &session,
                    &mut pending,
                    &mut threads,
                );
                // The next connect request is decided against the passive
                // clients it will see.
                drop(_turn);
                continue;
            }
            (Placement::Passive, None) => {
                let close = Close::new(close::FULL, "the server admits no passive clients");
                close_unread(&mut pending, socket_tx, close);
                continue;
            }
            (Placement::Refuse(close), _) => {
                signals.warning(format_args!("{} ({peer_addr})", close.reason));
                close_unread(&mut pending, socket_tx, close);
                continue;
            }
        }

        let mut rx = match holder {
            // disconnect previous client
            ChannelHolder::Transfer(handler) => {
                signals.debug("terminating previous connection");
                if connected.load(Ordering::Acquire) {
                    *close_slot.lock() = Some(Close::new(
                        close::REPLACED,
                        "another client took over the connection",
                    ));
                }
                connected.store(false, Ordering::Release);
                sender.close();
                handler.await.expect("joining communication handler failed")
            }
            ChannelHolder::Rx(rx) => rx,
        };
        // A reason meant for the previous connection must not close this one.
        close_slot.lock().take();

        // clean mesage queue and send sync signals
        rx.clear();
        #[cfg(test)]
        session.faults.cleared.pause_async().await;

        // Transfers are attached before the connection is published, so a
        // send never finds a client without them. Their control frames share
        // the state queue and are held back until the initial state is in
        // it: the client learns of an offer only after that state.
        let held = Arc::new(Mutex::new(Some(Vec::new())));
        let (lane_sender, lane_held) = (sender.clone(), held.clone());
        let generation = transfers.attach(Arc::new(move |message| {
            let mut held = lane_held.lock();
            match held.as_mut() {
                Some(held) => held.push(message),
                None => lane_sender.send(FastVec::Heap(message)),
            }
        }));

        // The granted role, the transfer limits and the heartbeat; the
        // writer sends them before anything of the queue.
        let prelude = prelude(&transfers, heartbeat);

        let client = ClientInfo::new(
            ClientInfo::next_serial(),
            peer_addr.clone(),
            Role::Active,
            description,
        );
        *seat.lock() = Some(client.clone());
        connected.store(true, Ordering::Release);
        let failure = if prelude.is_err() {
            Some("failed to serialize the role, the transfer limits or the heartbeat")
        } else if values.sync.iter().any(|v| v.sync().is_err()) {
            Some("failed to sync value after handshake")
        } else {
            // The low-priority lane synchronizes behind the normal one, so it
            // requests its own repaint once its states have arrived.
            let repaint = || serialize(&ServerHeader::Update(0.0));
            match (repaint(), repaint()) {
                (Ok(data), Ok(low)) => {
                    sender.send(data);
                    if low_priority {
                        sender.lane(true).send(low);
                    }
                    None
                }
                _ => Some("failed to serialize update message"),
            }
        };
        if let Some(error) = failure {
            // Drop only this client; the server keeps accepting connections.
            // The partial sync may have left producers waiting for this
            // client's acknowledgements, so release them.
            signals.error(error);
            connected.store(false, Ordering::Release);
            *seat.lock() = None;
            transfers.detach(generation);
            for v in values.ack.values() {
                v.reset();
            }
            for query in values.queries.values() {
                query.reset();
            }
            // Nothing was written to this client yet; tell it why it goes.
            close_unread(
                &mut pending,
                socket_tx,
                Close::new(close::CLOSED_BY_SERVER, error),
            );
            holder = ChannelHolder::Rx(rx);
            continue;
        }

        // The initial state is queued; the frames held back follow it, in
        // their order, and later ones go straight into the queue.
        {
            let mut held = held.lock();
            for message in held.take().into_iter().flatten() {
                sender.send(FastVec::Heap(message));
            }
        }
        // Questions asked during the sync waited for it; they follow the
        // initial state.
        for query in values.queries.values() {
            query.open();
        }
        let (chunk_tx, chunks) = mpsc::channel(1);
        let pump_engine = transfers.clone();
        let pump = tokio::spawn(async move {
            let pump = std::panic::AssertUnwindSafe(pump_engine.pump(generation, chunk_tx));
            // A panicking pump would leave the transfers stuck; fail them.
            if futures_util::FutureExt::catch_unwind(pump).await.is_err() {
                pump_engine.detach(generation);
            }
        });
        let sink_engine = transfers.clone();
        let sinks = tokio::spawn(async move { sink_engine.sink_worker(generation).await });
        let ticket_engine = transfers.clone();
        let tickets = tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(1));
            loop {
                every.tick().await;
                ticket_engine.expire_tickets();
            }
        });
        let lane = DataLane {
            chunks,
            generation,
            pump,
            sinks,
            tickets,
        };

        // After the transfers are attached, so a connect callback can send.
        signals.info(format_args!("client connected ({peer_addr})"));
        signals.on_connect(&client);

        let activity = socket_reader.activity();
        let answers = Arc::new(LaneAnswers::default());
        let reader_handler = tokio::spawn(reader(
            socket_reader,
            session.clone(),
            answers.clone(),
            client.clone(),
        ));
        let handler = tokio::spawn(writer(
            rx,
            socket_tx,
            prelude.unwrap_or_default(),
            reader_handler,
            activity,
            session.clone(),
            lane,
            answers,
            client,
        ));

        holder = ChannelHolder::Transfer(handler);
    }

    // No client is admitted any more. A passive client admitted after the
    // server's own close of every passive one is closed here.
    #[cfg(test)]
    session.faults.stopping.pause_async().await;
    if let Some(hub) = &passives {
        hub.close_all(Close::new(close::SERVER_STOPPED, "server stopped"));
    }
    let rx = match holder {
        // disconnect previous client
        ChannelHolder::Transfer(handler) => {
            signals.debug("terminating previous connection");
            if connected.load(Ordering::Acquire) {
                close_slot
                    .lock()
                    .get_or_insert_with(|| Close::new(close::SERVER_STOPPED, "server stopped"));
            }
            connected.store(false, Ordering::Release);
            sender.close();
            handler.await.expect("joining communication handler failed")
        }
        ChannelHolder::Rx(rx) => rx,
    };
    // A passive client that ends between frames closes within a second, one
    // stopped in the middle of a frame at once; the server thread joins the
    // threads once its runtime is shut down.
    let ended = async {
        for (done, _) in &threads {
            done.wait_async().await;
        }
    };
    if tokio::time::timeout(CLOSE_TIMEOUT, ended).await.is_err() {
        signals.warning("a passive client did not end within the stop's time");
    }
    (rx, threads.into_iter().map(|(_, handle)| handle).collect())
}

/// Sends `close` to a client the run loop will not serve, in a task of
/// `pending`, so the loop never waits for a client to read.
fn close_unread<L: Listener>(pending: &mut JoinSet<Accepted<L>>, mut sink: L::Sink, close: Close) {
    pending.spawn(async move {
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, sink.close(Some(close))).await;
        Accepted::Nothing
    });
}

/// Takes a new connection up to a passed protocol handshake and, with a
/// connect-request callback, up to the callback's decision.
///
/// While the web page is served, plain HTTP requests are answered here and
/// yield `None`. Failures never touch the current client's connection.
async fn accept_client<L: Listener>(
    connection: L::Connection,
    site: Option<Arc<WebSite>>,
    handshake: Handshake,
    admission: Admission,
    signals: SignalsManager,
    transfers: Engine,
) -> Accepted<L> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let connection = match L::serve_web(connection, site, &transfers, deadline, &signals).await {
        Served::Connection(connection) => connection,
        Served::Download(streaming) => return Accepted::Download(streaming),
        Served::Done => return Accepted::Nothing,
    };

    let client = match timeout_at(
        deadline,
        handshake_client::<L>(connection, &handshake, &signals),
    )
    .await
    {
        Ok(Some(client)) => client,
        Ok(None) => return Accepted::Nothing,
        Err(_) => {
            signals.warning("client handshake timed out");
            return Accepted::Nothing;
        }
    };
    if !signals.is_registered(ON_CONNECT_REQUEST_ID) {
        return Accepted::Client(client);
    }
    match decide(client, &admission, &signals).await {
        Some(client) => Accepted::Client(client),
        None => Accepted::Nothing,
    }
}

/// Ends a connect request when its decision ends, however it ends.
struct EndRequest(Arc<Request>);

impl Drop for EndRequest {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// How a connect request ended.
enum Decision {
    Accepted(OwnedMutexGuard<()>),
    /// The callback refused the client, or no callback answered.
    Refused,
    /// The client closed its connection.
    Left,
    /// The client sent messages before it was accepted.
    Sent,
    TimedOut,
}

impl From<Watched> for Decision {
    fn from(watched: Watched) -> Self {
        match watched {
            Watched::Left => Self::Left,
            Watched::Sent => Self::Sent,
        }
    }
}

/// Stands in for a deadline too far away for the clock.
const FAR_FUTURE: Duration = Duration::from_secs(60 * 60 * 24 * 365 * 30);

/// Asks the connect-request callback whether `client` may connect.
///
/// The client first learns how long the decision may take. Requests are
/// decided one at a time, and the time spent waiting for the turn counts.
/// The client is watched all the while: one that leaves ends its request,
/// so a later answer cannot let a departed client take over. Returns the
/// accepted client; a refused one is closed with the reason.
async fn decide<L: Listener>(
    mut client: ClientReady<L>,
    admission: &Admission,
    signals: &SignalsManager,
) -> Option<ClientReady<L>> {
    let now = Instant::now();
    let deadline = now
        .checked_add(admission.timeout)
        .unwrap_or(now + FAR_FUTURE);
    let millis = u32::try_from(admission.timeout.as_millis()).unwrap_or(u32::MAX);
    if let Ok(notice) = serialize::<_, 32>(&ServerHeader::ConnectPending(millis)) {
        let notice = Outgoing::Binary(notice.into_bytes());
        match timeout_at(deadline, client.socket_tx.send_frame(notice)).await {
            Ok(Ok(())) => {}
            // The client is gone or does not read.
            Ok(Err(_)) | Err(_) => return None,
        }
    }

    let (request, answer) = Request::new(
        client.peer_addr.clone(),
        client.role,
        client.description.clone(),
    );
    let _end = EndRequest(request.clone());
    let decision = timeout_at(deadline, async {
        // A client that leaves while it waits for its turn is never raised.
        let turn = tokio::select! {
            turn = admission.turn.clone().lock_owned() => turn,
            watched = client.socket_reader.watch() => return watched.into(),
        };
        signals.set_attached(ON_CONNECT_REQUEST_ID, Bytes::new(), request.clone());
        tokio::select! {
            accept = answer => match accept {
                Ok(true) => Decision::Accepted(turn),
                Ok(false) | Err(_) => Decision::Refused,
            },
            watched = client.socket_reader.watch() => watched.into(),
        }
    })
    .await
    .unwrap_or(Decision::TimedOut);

    let refusal = match decision {
        Decision::Accepted(turn) => {
            client.approved = true;
            client._turn = Some(turn);
            return Some(client);
        }
        Decision::Left => {
            signals.debug("a client left while its connect request was decided");
            return None;
        }
        Decision::Sent => {
            signals.warning(format_args!(
                "refused a client that sent messages before it was accepted ({})",
                client.peer_addr
            ));
            "the client sent messages before the server accepted it".to_string()
        }
        Decision::Refused => {
            signals.info(format_args!(
                "the connect-request callback refused a client ({})",
                client.peer_addr
            ));
            "the server refused the connection".to_string()
        }
        Decision::TimedOut => {
            signals.error(format_args!(
                "the connect-request callback did not answer within {:?}; refused the client ({})",
                admission.timeout, client.peer_addr
            ));
            "the server did not decide on the connection in time".to_string()
        }
    };
    let close = Close::new(close::REFUSED, refusal);
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, client.socket_tx.close(Some(close))).await;
    None
}

async fn handshake_client<L: Listener>(
    connection: L::Connection,
    handshake: &Handshake,
    signals: &SignalsManager,
) -> Option<ClientReady<L>> {
    let Opened {
        sink: mut socket_tx,
        source: socket_rx,
        peer_addr,
    } = L::open(connection, &handshake.origins, signals).await?;
    let mut socket_reader = SocketReader::new(socket_rx);

    match socket_reader.next().await {
        Err(e) => {
            if let Some(e) = e {
                signals.warning(e);
            }
            None
        }
        Ok(ClientMessage::Handshake(p, v, h)) => {
            if let Err(refusal) = check_handshake(handshake, p, v, h) {
                signals.warning(&refusal.log);
                // The caller's deadline bounds this as well.
                socket_tx.close(Some(refusal.close)).await;
                return None;
            }
            // The role and the description come in the handshake's frame; a
            // client that sends them later is not waited for.
            let (role, description) = match socket_reader.next_in_frame() {
                Some(Ok(ClientMessage::Join(role, description))) => (role, description),
                Some(Err(error)) => {
                    signals.warning(error);
                    return None;
                }
                Some(Ok(_)) | None => {
                    signals.warning("expected the client's role in its handshake frame");
                    return None;
                }
            };
            let description = match check_description(&description) {
                Ok(description) => description,
                Err(refusal) => {
                    signals.warning(&refusal.log);
                    socket_tx.close(Some(refusal.close)).await;
                    return None;
                }
            };
            Some(ClientReady {
                socket_tx,
                socket_reader,
                peer_addr,
                role,
                description,
                approved: false,
                _turn: None,
            })
        }
        Ok(_) => {
            signals.warning("expected handshake message from client");
            None
        }
    }
}

/// Checks a client's description: UTF-8, of at most [`MAX_DESCRIPTION`]
/// bytes. A client of this library checks it before it connects; this
/// refuses one that does not.
fn check_description(description: &[u8]) -> Result<String, Refusal> {
    if description.len() > MAX_DESCRIPTION {
        let told = format!("the client description is longer than {MAX_DESCRIPTION} bytes");
        let log = format!(
            "refused a client whose description is {} bytes",
            description.len()
        );
        return Err(Refusal::new(close::REFUSED, &told, log));
    }
    match std::str::from_utf8(description) {
        Ok(description) => Ok(description.to_string()),
        Err(_) => Err(Refusal::new(
            close::REFUSED,
            "the client description is not UTF-8",
            "refused a client whose description is not UTF-8",
        )),
    }
}

/// Why a handshake is refused.
struct Refusal {
    /// What the client is told. It is sent before the client has proved
    /// anything, so it says nothing about what the server expects.
    close: Close,
    /// What the server logs.
    log: String,
}

impl Refusal {
    fn new(code: u16, told: &str, log: impl Into<String>) -> Self {
        Self {
            close: Close::new(code, told),
            log: log.into(),
        }
    }
}

/// Checks a client's handshake.
///
/// The token is checked before the application version, so a client without
/// the token learns nothing about the version.
fn check_handshake(
    server_handshake: &Handshake,
    client_protocol: u16,
    version: Option<u64>,
    token: Option<String>,
) -> Result<(), Refusal> {
    if client_protocol != PROTOCOL_VERSION {
        // The protocol version is the library's and no secret; naming both
        // tells the user which side to update.
        let told = format!(
            "the server uses protocol version {PROTOCOL_VERSION}, the client {client_protocol}"
        );
        let log = format!(
            "attempted to connect with wrong protocol version: expected {}, got {}",
            PROTOCOL_VERSION, client_protocol
        );
        return Err(Refusal::new(close::PROTOCOL_MISMATCH, &told, log));
    }

    if let Some(server_token) = &server_handshake.token {
        match token {
            Some(client_token) => {
                if !tokens_match(&client_token, server_token) {
                    return Err(Refusal::new(
                        close::TOKEN_REJECTED,
                        "the server rejected the token",
                        "attempted to connect with wrong token",
                    ));
                }
            }
            _ => {
                return Err(Refusal::new(
                    close::TOKEN_REJECTED,
                    "the server requires a token",
                    "client token missing",
                ));
            }
        }
    }

    if let Some(server_version) = server_handshake.version {
        match version {
            Some(client_version) => {
                if client_version != server_version {
                    let log = format!(
                        "attempted to connect with wrong version: expected {}, got {}",
                        server_version, client_version
                    );
                    return Err(Refusal::new(
                        close::VERSION_MISMATCH,
                        "the server requires another application version",
                        log,
                    ));
                }
            }
            _ => {
                return Err(Refusal::new(
                    close::VERSION_MISMATCH,
                    "the server requires an application version",
                    "client version missing",
                ));
            }
        }
    }

    Ok(())
}

/// Compares tokens in constant time, so the time taken does not reveal how
/// much of a wrong token matched. Only a length mismatch returns early.
fn tokens_match(client_token: &str, server_token: &str) -> bool {
    let (client, server) = (client_token.as_bytes(), server_token.as_bytes());
    if client.len() != server.len() {
        return false;
    }
    let difference = client
        .iter()
        .zip(server)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    std::hint::black_box(difference) == 0
}

/// Reads the client's frames. Answers to the marks of the low-priority lane go
/// to the writer through `answers`.
async fn reader<S: FrameSource>(
    mut socket_rx: SocketReader<S>,
    session: Session,
    answers: Arc<LaneAnswers>,
    client: ClientInfo,
) {
    let Session {
        sender,
        connected,
        values,
        signals,
        transfers,
        ..
    } = session;
    loop {
        // read the message
        let result_message = socket_rx.next().await;

        // check if not connected
        if !connected.load(Ordering::Acquire) {
            signals.debug("read thread is closing");
            signals.reset();
            break;
        }

        match result_message {
            Err(e) => {
                if let Some(e) = e {
                    signals.warning(e);
                }
                connected.store(false, Ordering::Release);
                signals.reset();
                break;
            }
            Ok(ClientMessage::Ack(id)) => match values.ack.get(&id) {
                Some(val) => val.acknowledge(),
                None => signals.error(format_args!(
                    "value with id {} not found for Acknowledge",
                    id
                )),
            },
            Ok(ClientMessage::AckKey(id, key)) => match values.ack.get(&id) {
                Some(val) => val.acknowledge_key(key),
                None => signals.error(format_args!(
                    "value with id {} not found for Acknowledge",
                    id
                )),
            },
            Ok(ClientMessage::Value(id, type_id, signal, data)) => match values.values.get(&id) {
                Some(val) => {
                    if let Err(e) = val.update_value(type_id, signal, data) {
                        signals.error(format_args!("value updating failed: {}", e));
                    }
                }
                None => signals.error(format_args!("value with id {} not found", id)),
            },
            Ok(ClientMessage::Signal(id, type_id, data)) => match values.signals.get(&id) {
                Some(val) => {
                    if let Err(e) = val.update_signal(type_id, data) {
                        signals.error(format_args!("signal updating failed: {}", e));
                    }
                }
                None => signals.error(format_args!("value with id {} not found", id)),
            },
            Ok(ClientMessage::Message(data)) => {
                signals.client_message(&client, data);
            }
            Ok(ClientMessage::Handshake(_, _, _)) => {
                signals.error("unexpected handshake message after connection established");
            }
            Ok(ClientMessage::Join(..)) => {
                signals.error("unexpected role message after connection established");
            }
            // The engine never waits here: sinks that block have a worker.
            Ok(ClientMessage::Transfer(endpoint, frame, payload)) => {
                transfers.handle_frame(endpoint, frame, payload);
            }
            Ok(ClientMessage::LaneAck) => answers.answer(),
            Ok(ClientMessage::Request(id, type_id, number, data)) => match values.requests.get(&id)
            {
                Some(request) => {
                    if let Err(e) = request.receive(type_id, number, data) {
                        signals.error(format_args!("request failed: {}", e));
                    }
                }
                None => {
                    // Possible when the layouts differ, as the handshake
                    // checks them only for a server given a version. The
                    // client is told, or it waits for good.
                    let message = format!("Request with id {id} not found");
                    if let Ok(failure) = ServerHeader::serialize_request_failed(
                        id,
                        number,
                        RequestFailure::Protocol,
                        &message,
                    ) {
                        sender.send(failure);
                    }
                    signals.error(message);
                }
            },
            Ok(ClientMessage::RequestCancel(id, number)) => match values.requests.get(&id) {
                Some(request) => request.cancel(number),
                None => signals.error(format_args!("Request with id {} not found", id)),
            },
            Ok(ClientMessage::QueryAnswer(id, type_id, number, data)) => {
                match values.queries.get(&id) {
                    Some(query) => {
                        if let Err(e) = query.answer(type_id, number, data) {
                            signals.error(format_args!("query failed: {}", e));
                        }
                    }
                    None => signals.error(format_args!("Query with id {} not found", id)),
                }
            }
            Ok(ClientMessage::QueryFailed(id, number, failure, message)) => {
                match values.queries.get(&id) {
                    Some(query) => {
                        if let Err(e) = query.failed(number, failure, message) {
                            signals.error(e);
                        }
                    }
                    None => signals.error(format_args!("Query with id {} not found", id)),
                }
            }
        }
    }

    // send close signal to writing thread if reading fails
    signals.debug("terminating write thread");
    sender.close();
}

/// After this many frames of the normal lane in a row, the writer sends a
/// waiting frame of the low-priority lane or a file chunk first, taking turns
/// between the two. A busy normal lane then slows the other lanes down but
/// never stops them.
pub(crate) const STARVATION_GUARD: usize = 8;

/// The client's answers to the marks of the low-priority lane, counted by the
/// reader for the writer.
///
/// A counter instead of a queue: a client that sends answers without end
/// costs the server no memory, and the writer takes all of them in one step.
#[derive(Default)]
struct LaneAnswers {
    count: AtomicUsize,
    arrived: Notify,
}

impl LaneAnswers {
    fn answer(&self) {
        self.count.fetch_add(1, Ordering::AcqRel);
        self.arrived.notify_one();
    }

    /// The answers that arrived since the last call.
    fn take(&self) -> usize {
        self.count.swap(0, Ordering::AcqRel)
    }
}

/// The low-priority lane of one connection.
///
/// The client answers the mark that follows every frame once it has handled
/// that frame, so the bytes of unanswered frames are still on the way. The
/// lane sends while they are below the window, so it never fills the socket
/// buffers with bulk data that a normal message would wait behind.
struct LowLane {
    receiver: DataReceiver,
    open: bool,
    window: usize,
    /// The bytes of every frame whose mark is unanswered, oldest first.
    unanswered: VecDeque<usize>,
    in_flight: usize,
}

impl LowLane {
    fn new(receiver: LaneReceiver, window: usize) -> Self {
        Self {
            receiver: DataReceiver::new(receiver),
            open: true,
            window,
            unanswered: VecDeque::new(),
            in_flight: 0,
        }
    }

    fn has_room(&self) -> bool {
        self.open && self.in_flight < self.window
    }

    fn sent(&mut self, len: usize) {
        self.in_flight += len;
        self.unanswered.push_back(len);
    }

    /// Returns the bytes of the `count` oldest unanswered frames to the
    /// window. Answers beyond the marks that were sent are ignored.
    fn answered(&mut self, count: usize) {
        let count = count.min(self.unanswered.len());
        for len in self.unanswered.drain(..count) {
            self.in_flight -= len;
        }
    }
}

enum Next {
    Message(Option<SenderData>),
    Low(Option<SenderData>),
    Chunk(Vec<u8>),
    Ping,
}

/// A frame of the low-priority lane or a file chunk that is ready now; the
/// chunk first with `chunk_first`.
fn lagging(
    low: &mut LowLane,
    chunks: &mut mpsc::Receiver<Vec<u8>>,
    chunks_open: bool,
    chunk_first: bool,
) -> Option<Next> {
    let chunk = |chunks: &mut mpsc::Receiver<Vec<u8>>| match chunks_open {
        true => chunks.try_recv().ok().map(Next::Chunk),
        false => None,
    };
    if chunk_first && let Some(chunk) = chunk(chunks) {
        return Some(chunk);
    }
    if low.has_room()
        && let Some(message) = low.receiver.next().now_or_never()
    {
        return Some(Next::Low(message));
    }
    match chunk_first {
        true => None,
        false => chunk(chunks),
    }
}

/// The first frame of an active connection: the granted role, which the
/// client requires before anything else, the transfer limits, which it needs
/// before any transfer frame, and, with a heartbeat, its timeout.
fn prelude(transfers: &Engine, heartbeat: Option<Heartbeat>) -> Result<Bytes, ()> {
    let limits = transfers.limits();
    let limits = ServerHeader::TransferLimits(
        u32::try_from(limits.window).unwrap_or(u32::MAX),
        limits.chunk as u32,
    );
    let mut frame = serialize::<_, 32>(&ServerHeader::Role(Role::Active))?;
    frame.extend_from_data(&serialize::<_, 32>(&limits)?);
    if let Some(heartbeat) = heartbeat {
        let timeout = ServerHeader::Heartbeat(heartbeat.timeout_millis());
        frame.extend_from_data(&serialize::<_, 32>(&timeout)?);
    }
    Ok(frame.into_bytes())
}

#[allow(clippy::too_many_arguments)]
async fn writer<K: FrameSink>(
    rx: MessageReceiver,
    mut websocket: K,
    prelude: Bytes,
    reader_handle: tokio::task::JoinHandle<()>,
    activity: Arc<Activity>,
    session: Session,
    lane: DataLane,
    answers: Arc<LaneAnswers>,
    client: ClientInfo,
) -> MessageReceiver {
    let Session {
        connected,
        close: close_slot,
        seat,
        values,
        signals,
        heartbeat,
        transfers,
        ..
    } = session;
    // The server's reason for ending the connection, if it ends it.
    let close = || close_slot.lock().take();
    let DataLane {
        mut chunks,
        generation,
        pump,
        sinks,
        tickets,
    } = lane;
    let mut chunks_open = true;

    let MessageReceiver { normal, low } = rx;
    let mut data_receiver = DataReceiver::new(normal);
    let window = usize::try_from(transfers.limits().window).unwrap_or(usize::MAX);
    let mut low = LowLane::new(low, window);
    let lane_mark = serialize::<_, 32>(&ServerHeader::LaneMark)
        .map(FastVec::into_bytes)
        .unwrap_or_default();
    let keep_alive = serialize::<_, 32>(&ServerHeader::KeepAlive)
        .map(FastVec::into_bytes)
        .unwrap_or_default();
    // Whether a message went out since the last ping; a ping is invisible
    // to the page of a web client, so only messages count.
    let mut sent_message = true;
    let mut normal_streak = 0;
    // Whether the starvation guard's next turn belongs to the file lane.
    let mut chunk_turn = false;

    // The connection counts as heard from when it starts, however long the
    // initial synchronization took.
    activity.touch();
    let mut pings = heartbeat::pings(heartbeat);

    // The connection's own first frame goes before anything of the queue: a
    // producer that saw the previous connection may still queue a message
    // after the queue was cleared for this one.
    'serve: {
        if !send(
            &mut websocket,
            Outgoing::Binary(prelude),
            heartbeat,
            &activity,
            &signals,
        )
        .await
        {
            break 'serve;
        }
        loop {
            // Taken on every turn, so answers never wait behind the lanes, and
            // a flood of them costs one step.
            low.answered(answers.take());
            let due = if normal_streak >= STARVATION_GUARD {
                normal_streak = 0;
                let due = lagging(&mut low, &mut chunks, chunks_open, chunk_turn);
                match due {
                    Some(Next::Low(_)) => chunk_turn = true,
                    Some(Next::Chunk(_)) => chunk_turn = false,
                    _ => {}
                }
                due
            } else {
                None
            };
            // Pings go first, so a long burst of state messages cannot starve
            // the heartbeat. The low-priority lane and then file data go only
            // when no normal message waits, apart from the starvation guard. An
            // answer only wakes an idle writer, so answers cannot hold up a lane.
            // Every branch is cancel safe: each only awaits a channel, a
            // notification or a timer tick, and a missed tick is delivered by
            // the next poll.
            let next = match due {
                Some(next) => next,
                None => tokio::select! {
                    biased;
                    () = next_ping(&mut pings) => Next::Ping,
                    message = data_receiver.next() => Next::Message(message),
                    message = low.receiver.next(), if low.has_room() => Next::Low(message),
                    chunk = chunks.recv(), if chunks_open => match chunk {
                        Some(chunk) => Next::Chunk(chunk),
                        None => {
                            chunks_open = false;
                            continue;
                        }
                    },
                    () = answers.arrived.notified() => continue,
                },
            };

            let (message, mark) = match next {
                Next::Message(Some(message)) => {
                    // if not connected, stop thread
                    if !connected.load(Ordering::Acquire) {
                        unless_silent(websocket.close(close()), heartbeat, &activity).await;
                        break;
                    }
                    normal_streak += 1;
                    (Outgoing::Binary(message.into_bytes()), false)
                }
                Next::Low(Some(message)) => {
                    if !connected.load(Ordering::Acquire) {
                        unless_silent(websocket.close(close()), heartbeat, &activity).await;
                        break;
                    }
                    normal_streak = 0;
                    low.sent(message.len());
                    (Outgoing::Binary(message.into_bytes()), true)
                }
                Next::Low(None) => {
                    low.open = false;
                    continue;
                }
                Next::Chunk(chunk) => {
                    if !connected.load(Ordering::Acquire) {
                        unless_silent(websocket.close(close()), heartbeat, &activity).await;
                        break;
                    }
                    normal_streak = 0;
                    (Outgoing::Binary(chunk.into()), false)
                }
                // check if message is terminate signal
                Next::Message(None) => {
                    signals.debug("closing the connection");
                    unless_silent(websocket.close(close()), heartbeat, &activity).await;
                    break;
                }
                Next::Ping => {
                    if let Some(heartbeat) = heartbeat
                        && activity.silent_for() >= heartbeat.timeout
                    {
                        report_silent(&signals, heartbeat);
                        break;
                    }
                    if !std::mem::take(&mut sent_message)
                        && !send(
                            &mut websocket,
                            Outgoing::Binary(keep_alive.clone()),
                            heartbeat,
                            &activity,
                            &signals,
                        )
                        .await
                    {
                        break;
                    }
                    (Outgoing::Ping, false)
                }
            };

            sent_message |= matches!(message, Outgoing::Binary(_));
            if !send(&mut websocket, message, heartbeat, &activity, &signals).await {
                break;
            }
            if mark
                && !send(
                    &mut websocket,
                    Outgoing::Binary(lane_mark.clone()),
                    heartbeat,
                    &activity,
                    &signals,
                )
                .await
            {
                break;
            }
        }
    }

    reader_handle.abort();
    let _ = reader_handle.await;
    // Every unfinished transfer fails as disconnected.
    transfers.detach(generation);
    pump.abort();
    sinks.abort();
    tickets.abort();
    // A reader that ends the connection itself drops the client's pending
    // changes; an aborted one never gets there, so their callbacks would
    // otherwise run after the disconnect.
    signals.reset();

    signals.info("client disconnected");
    connected.store(false, Ordering::Release);
    {
        // The next client is published only after this writer has ended, so
        // the seat still holds this one; checked all the same.
        let mut seat = seat.lock();
        if seat.as_ref() == Some(&client) {
            *seat = None;
        }
    }
    // The reader is gone, so no answer slips in; every question fails
    // before `on_disconnect` runs, so it sees no busy query.
    for query in values.queries.values() {
        query.reset();
    }
    signals.on_disconnect(&client);

    // reset all pendings values
    for v in values.ack.values() {
        v.reset();
    }
    // Answers of requests from this connection are dropped.
    for request in values.requests.values() {
        request.reset();
    }

    MessageReceiver {
        normal: data_receiver.finalize(),
        low: low.receiver.finalize(),
    }
}

/// Sends `frame`, and reports whether the connection still works.
///
/// A dead client stops reading, so a send can wait for buffer space forever;
/// the heartbeat also ends such a send.
async fn send<K: FrameSink>(
    websocket: &mut K,
    frame: Outgoing,
    heartbeat: Option<Heartbeat>,
    activity: &Activity,
    signals: &SignalsManager,
) -> bool {
    match unless_silent(websocket.send_frame(frame), heartbeat, activity).await {
        Some(Ok(())) => true,
        Some(Err(e)) => {
            signals.warning(format_args!("sending message to client failed: {e}"));
            false
        }
        None => {
            if let Some(heartbeat) = heartbeat {
                report_silent(signals, heartbeat);
            }
            false
        }
    }
}

// A helper struct to receive from MessageReceiver and create micro-batches
/// Messages larger than this are not merged with others into one frame:
/// appending would copy them again, and they fill a frame on their own. In
/// the `burst` benchmark merging 16 KiB messages is a gain and merging
/// 100 KiB messages a loss.
pub(crate) const MERGE_LIMIT: usize = 64 * 1024;

struct DataReceiver {
    rx: LaneReceiver,
    send_next: Option<(SenderData, bool)>,
    is_closed: bool,
}

impl DataReceiver {
    fn new(rx: LaneReceiver) -> Self {
        Self {
            rx,
            send_next: None,
            is_closed: false,
        }
    }

    async fn next(&mut self) -> Option<SenderData> {
        let (mut msg, send_now) = match self.send_next.take() {
            Some(next) => next,
            None if self.is_closed => return None,
            None => match self.rx.recv().await {
                Some(Some(next)) => next,
                None | Some(None) => return None,
            },
        };

        if send_now || msg.len() > MERGE_LIMIT {
            return Some(msg);
        }

        let mut counter = 1;
        while counter < MAX_MSG_COUNT && msg.len() < FRAME_FLUSH_SIZE {
            match self.rx.try_recv() {
                Ok(Some((next_msg, send_now))) => {
                    if send_now || next_msg.len() > MERGE_LIMIT {
                        self.send_next = Some((next_msg, send_now));
                        break;
                    }
                    msg.extend_from(&next_msg);
                    counter += 1;
                }
                Err(TryRecvError::Empty) => break,
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    self.is_closed = true;
                    break;
                }
            }
        }
        Some(msg)
    }

    fn finalize(self) -> LaneReceiver {
        self.rx
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::unbounded_channel;

    use super::{DataReceiver, MERGE_LIMIT};
    use crate::protocol::{FRAME_FLUSH_SIZE, FastVec, MAX_MSG_COUNT};
    use crate::server_core::net::sender::SenderData;

    fn data(size: usize) -> SenderData {
        SenderData::Owned(FastVec::Heap((0..size).map(|i| (i % 251) as u8).collect()))
    }

    async fn frames(messages: Vec<(SenderData, bool)>) -> Vec<Vec<u8>> {
        let (tx, rx) = unbounded_channel();
        for message in messages {
            tx.send(Some(message)).unwrap();
        }
        drop(tx);
        let mut receiver = DataReceiver::new(rx);
        let mut frames = Vec::new();
        while let Some(frame) = receiver.next().await {
            frames.push(frame.into_bytes().to_vec());
        }
        frames
    }

    fn bytes(size: usize) -> Vec<u8> {
        data(size).into_bytes().to_vec()
    }

    fn joined(sizes: &[usize]) -> Vec<u8> {
        sizes.iter().flat_map(|size| bytes(*size)).collect()
    }

    #[tokio::test]
    async fn data_receiver_batches_messages_up_to_the_merge_limit() {
        let frames = frames(vec![(data(MERGE_LIMIT), false), (data(10), false)]).await;
        assert_eq!(frames, [joined(&[MERGE_LIMIT, 10])]);
    }

    /// A message above the merge limit is never copied into another frame,
    /// before or after the messages around it.
    #[tokio::test]
    async fn data_receiver_sends_large_messages_alone() {
        let frames = frames(vec![
            (data(5), false),
            (data(MERGE_LIMIT + 1), false),
            (data(6), false),
            (data(7), false),
        ])
        .await;
        assert_eq!(frames, [bytes(5), bytes(MERGE_LIMIT + 1), joined(&[6, 7])]);
    }

    /// A frame is sent once it has reached the flush size; what follows
    /// starts the next frame.
    #[tokio::test]
    async fn data_receiver_sends_a_frame_that_reached_the_flush_size() {
        let count = FRAME_FLUSH_SIZE / MERGE_LIMIT;
        let mut messages: Vec<_> = (0..count).map(|_| (data(MERGE_LIMIT), false)).collect();
        messages.push((data(11), false));
        let frames = frames(messages).await;
        assert_eq!(frames, [joined(&vec![MERGE_LIMIT; count]), bytes(11)]);
    }

    /// One message short of the flush size, the frame still takes the next.
    #[tokio::test]
    async fn data_receiver_merges_below_the_flush_size() {
        let count = FRAME_FLUSH_SIZE / MERGE_LIMIT;
        let mut sizes = vec![MERGE_LIMIT; count - 1];
        sizes.extend([MERGE_LIMIT - 1, 11]);
        let messages = sizes.iter().map(|size| (data(*size), false)).collect();
        let frames = frames(messages).await;
        assert_eq!(frames, [joined(&sizes)]);
    }

    #[tokio::test]
    async fn data_receiver_keeps_immediate_message_separate() {
        let (tx, rx) = unbounded_channel();
        tx.send(Some((data(10), false))).unwrap();
        tx.send(Some((data(11), true))).unwrap();
        tx.send(Some((data(5), false))).unwrap();
        drop(tx);

        let mut receiver = DataReceiver::new(rx);
        assert_eq!(
            receiver.next().await.unwrap().into_bytes(),
            data(10).into_bytes()
        );
        assert_eq!(
            receiver.next().await.unwrap().into_bytes(),
            data(11).into_bytes()
        );
        assert_eq!(
            receiver.next().await.unwrap().into_bytes(),
            data(5).into_bytes()
        );
        assert!(receiver.next().await.is_none());
    }

    fn shared(size: usize) -> SenderData {
        SenderData::Shared(data(size).into_bytes())
    }

    /// The same messages, once all owned and once with every other one
    /// shared, give the same frames: a shared message merges like an owned
    /// one, before or after it.
    #[tokio::test]
    async fn data_receiver_merges_shared_messages_like_owned_ones() {
        let sizes = [10, 20, 5, 40, MERGE_LIMIT, 7, 3, 11];
        let owned = sizes.iter().map(|size| (data(*size), false)).collect();
        let mixed = sizes
            .iter()
            .enumerate()
            .map(|(index, size)| match index % 2 {
                0 => (shared(*size), false),
                _ => (data(*size), false),
            })
            .collect();
        let owned = frames(owned).await;
        assert_eq!(owned, [joined(&sizes)]);
        assert_eq!(frames(mixed).await, owned);
    }

    #[tokio::test]
    async fn data_receiver_merges_an_owned_message_after_a_shared_one() {
        let frames = frames(vec![(shared(10), false), (data(5), false)]).await;
        assert_eq!(frames, [joined(&[10, 5])]);
    }

    #[tokio::test]
    async fn data_receiver_merges_a_shared_message_after_an_owned_one() {
        let frames = frames(vec![(data(10), false), (shared(5), false)]).await;
        assert_eq!(frames, [joined(&[10, 5])]);
    }

    /// A shared message above the merge limit goes alone and is not copied:
    /// the frame holds the very bytes the other holders keep.
    #[tokio::test]
    async fn data_receiver_sends_a_large_shared_message_alone_without_a_copy() {
        let large = data(MERGE_LIMIT + 1).into_bytes();
        let (tx, rx) = unbounded_channel();
        tx.send(Some((data(5), false))).unwrap();
        tx.send(Some((SenderData::Shared(large.clone()), false)))
            .unwrap();
        tx.send(Some((data(6), false))).unwrap();
        drop(tx);

        let mut receiver = DataReceiver::new(rx);
        assert_eq!(receiver.next().await.unwrap().into_bytes(), bytes(5));
        let frame = receiver.next().await.unwrap().into_bytes();
        assert_eq!(frame.as_ptr(), large.as_ptr());
        assert_eq!(frame, large);
        assert_eq!(receiver.next().await.unwrap().into_bytes(), bytes(6));
        assert!(receiver.next().await.is_none());
    }

    /// A shared message that a merge extends is copied, never written to.
    #[tokio::test]
    async fn data_receiver_leaves_a_merged_shared_message_untouched() {
        let first = data(10).into_bytes();
        let (tx, rx) = unbounded_channel();
        tx.send(Some((SenderData::Shared(first.clone()), false)))
            .unwrap();
        tx.send(Some((data(5), false))).unwrap();
        drop(tx);

        let mut receiver = DataReceiver::new(rx);
        let frame = receiver.next().await.unwrap().into_bytes();
        assert_eq!(frame.as_ref(), joined(&[10, 5]));
        assert_eq!(first, bytes(10));
    }

    #[tokio::test]
    async fn data_receiver_respects_message_count_limit() {
        let marker = |index: usize| (index % 251) as u8;
        let (tx, rx) = unbounded_channel();
        for index in 0..MAX_MSG_COUNT + 2 {
            tx.send(Some((FastVec::Heap(vec![marker(index)]).into(), false)))
                .unwrap();
        }
        drop(tx);

        let mut receiver = DataReceiver::new(rx);
        assert_eq!(
            receiver.next().await.unwrap().into_bytes().as_ref(),
            (0..MAX_MSG_COUNT).map(marker).collect::<Vec<_>>()
        );
        assert_eq!(
            receiver.next().await.unwrap().into_bytes().as_ref(),
            [marker(MAX_MSG_COUNT), marker(MAX_MSG_COUNT + 1)]
        );
        assert!(receiver.next().await.is_none());
    }
}

#[cfg(test)]
#[path = "passive_tests.rs"]
mod passive_tests;

#[cfg(test)]
mod run_tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::atomic::AtomicUsize;

    use bytes::Bytes;
    use futures_util::SinkExt;
    use parking_lot::RwLock;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::file_transfer::engine::Role;
    use crate::file_transfer::shared::TransferShared;
    use crate::file_transfer::source::Source;
    use crate::file_transfer::{TransferError, TransferProfile};
    use crate::protocol::Role as ClientRole;
    use crate::protocol::file_transfer::{FileEntry, OfferBody};
    use crate::protocol::{ClientHeader, FastVec};
    use crate::server_core::net::transport::Incoming;
    use crate::server_core::net::transport::memory::{self, MemoryClient, MemoryConnector};
    use crate::server_core::server::{Acknowledge, SyncTrait};
    use crate::server_core::signals::{Claim, LOGGING_ID};

    /// Fails only its first connection sync.
    struct FailFirstSync(AtomicUsize);

    impl SyncTrait for FailFirstSync {
        fn sync(&self) -> Result<(), ()> {
            match self.0.fetch_add(1, Ordering::AcqRel) {
                0 => Err(()),
                _ => Ok(()),
            }
        }
    }

    struct ResetProbe(AtomicBool);

    impl Acknowledge for ResetProbe {
        fn acknowledge(&self) {}

        fn reset(&self) {
            self.0.store(true, Ordering::Release);
        }
    }

    fn handshake() -> Vec<u8> {
        handshake_as(ClientRole::Active, "")
    }

    /// A handshake frame that asks for `role` with `description`.
    fn handshake_as(role: ClientRole, description: &str) -> Vec<u8> {
        crate::protocol::handshake_frame(PROTOCOL_VERSION, None, None, role, description)
    }

    /// Opens an in-memory connection and sends the protocol handshake.
    fn connect(connector: &MemoryConnector) -> MemoryClient {
        let client = connector.connect().unwrap();
        client
            .send
            .send(Incoming::Binary(handshake().into()))
            .unwrap();
        client
    }

    const TEST_HEARTBEAT: Heartbeat = Heartbeat {
        timeout: Duration::from_millis(400),
    };
    const DEADLINE: Duration = Duration::from_secs(5);
    /// How long the tests' connect-request callbacks may take.
    const REQUEST_TIMEOUT: Duration = Duration::from_millis(500);
    /// The endpoint the tests send transfers on.
    const ENDPOINT: u64 = 1000;

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// Polls `condition` until it holds; `false` if it did not within `within`.
    async fn until(within: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + within;
        while !condition() {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        true
    }

    /// The connection loop with one pending state that records its reset.
    struct TestServer {
        sender: MessageSender,
        connected: Arc<AtomicBool>,
        seat: Seat,
        stop_event: Event,
        probe: Arc<ResetProbe>,
        transfers: Engine,
        faults: Arc<SessionFaults>,
        handle: JoinHandle<(MessageReceiver, Vec<std::thread::JoinHandle<()>>)>,
    }

    impl TestServer {
        /// Runs the loop on in-memory connections.
        fn memory(heartbeat: Option<Heartbeat>) -> (Self, MemoryConnector) {
            Self::memory_with(heartbeat, SignalsManager::new(), Vec::new())
        }

        fn memory_with(
            heartbeat: Option<Heartbeat>,
            signals: SignalsManager,
            sync: Vec<Arc<dyn SyncTrait>>,
        ) -> (Self, MemoryConnector) {
            let (listener, connector) = memory::listener();
            let admission = (ClientPolicy::Replace, REQUEST_TIMEOUT);
            let server = Self::run(listener, heartbeat, signals, sync, admission);
            (server, connector)
        }

        /// Runs the loop on in-memory connections with `policy`.
        fn memory_policy(policy: ClientPolicy, signals: SignalsManager) -> (Self, MemoryConnector) {
            Self::memory_admission(policy, REQUEST_TIMEOUT, signals)
        }

        /// Runs the loop on in-memory connections with `policy` and the time
        /// a connect-request callback may take.
        fn memory_admission(
            policy: ClientPolicy,
            request_timeout: Duration,
            signals: SignalsManager,
        ) -> (Self, MemoryConnector) {
            let (listener, connector) = memory::listener();
            let admission = (policy, request_timeout);
            let server = Self::run(listener, None, signals, Vec::new(), admission);
            (server, connector)
        }

        /// Runs the loop on WebSockets over TCP.
        async fn tcp(heartbeat: Option<Heartbeat>) -> (Self, SocketAddr) {
            let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            let listener = crate::server_core::net::transport::SocketListener::new(listener);
            let server = Self::run(
                listener,
                heartbeat,
                SignalsManager::new(),
                Vec::new(),
                (ClientPolicy::Replace, REQUEST_TIMEOUT),
            );
            (server, addr)
        }

        fn run<L: Listener>(
            listener: L,
            heartbeat: Option<Heartbeat>,
            signals: SignalsManager,
            sync: Vec<Arc<dyn SyncTrait>>,
            (policy, request_timeout): (ClientPolicy, Duration),
        ) -> Self {
            let (sender, rx) = MessageSender::new();
            let connected = Arc::new(AtomicBool::new(false));
            let stop_event = Event::new();
            let probe = Arc::new(ResetProbe(AtomicBool::new(false)));
            let mut values = ServerStatesList {
                sync,
                ..Default::default()
            };
            values.ack.insert(1, probe.clone());
            let transfers = Engine::new(crate::file_transfer::engine::Side::Server, None);
            let seat = Seat::default();
            let faults = Arc::<SessionFaults>::default();
            let handle = tokio::spawn(run(
                listener,
                rx,
                stop_event.clone(),
                Handshake {
                    version: None,
                    token: None,
                    origins: Default::default(),
                },
                Arc::new(RwLock::new(None)),
                Session {
                    sender: sender.clone(),
                    connected: connected.clone(),
                    close: CloseSlot::default(),
                    seat: seat.clone(),
                    policy,
                    request_timeout,
                    values,
                    signals,
                    heartbeat,
                    transfers: transfers.clone(),
                    low_priority: false,
                    passives: None,
                    max_passive: 0,
                    faults: faults.clone(),
                },
            ));
            Self {
                sender,
                connected,
                seat,
                stop_event,
                probe,
                transfers,
                faults,
                handle,
            }
        }

        fn connected(&self) -> bool {
            self.connected.load(Ordering::Acquire)
        }

        /// The connected clients, as `Server::clients` lists them.
        fn clients(&self) -> Vec<ClientInfo> {
            seated(&self.seat, &self.connected)
        }

        /// Offers one byte on [`ENDPOINT`].
        fn send_transfer(&self) -> Result<Arc<TransferShared>, TransferError> {
            let body = OfferBody {
                name: "a".to_string(),
                files: vec![FileEntry {
                    name: "a".to_string(),
                    size: 1,
                    modified: None,
                }],
            };
            self.transfers
                .send(ENDPOINT, body, Bytes::new(), Source::bytes(vec![1]))
        }

        fn released(&self) -> bool {
            self.probe.0.load(Ordering::Acquire)
        }

        async fn stop(self) {
            self.connected.store(false, Ordering::Release);
            self.stop_event.set();
            self.sender.close();
            tokio::time::timeout(DEADLINE, self.handle)
                .await
                .expect("the server did not stop")
                .unwrap();
        }
    }

    /// Records the frames a writer sends.
    /// Logs the frames a writer sends after its prelude, which it checks
    /// comes first.
    struct FrameLog(mpsc::UnboundedSender<Outgoing>, Option<Bytes>);

    /// The prelude the writer tests pass.
    const PRELUDE: &[u8] = b"prelude";

    impl FrameSink for FrameLog {
        async fn send_frame(&mut self, frame: Outgoing) -> Result<(), String> {
            if let Some(prelude) = self.1.take() {
                assert!(matches!(&frame, Outgoing::Binary(sent) if *sent == prelude));
                return Ok(());
            }
            self.0
                .send(frame)
                .map_err(|_| "the log is gone".to_string())
        }

        async fn close(&mut self, _close: Option<Close>) {}
    }

    /// A writer started on messages queued before it starts, so the lane it
    /// picks first is deterministic.
    struct WriterRun {
        frames: mpsc::UnboundedReceiver<Outgoing>,
        answers: Arc<LaneAnswers>,
        sender: MessageSender,
        handle: JoinHandle<MessageReceiver>,
    }

    impl WriterRun {
        /// Starts the writer with a low-priority window of `window` bytes and
        /// `chunk` waiting in the file lane.
        fn start(
            sender: MessageSender,
            rx: MessageReceiver,
            window: u64,
            chunk: Option<Vec<u8>>,
        ) -> Self {
            let transfers = Engine::new(crate::file_transfer::engine::Side::Server, None);
            transfers.set_limits(crate::file_transfer::TransferLimits::new(window, 1).unwrap());
            let (log, frames) = mpsc::unbounded_channel();
            let (chunk_tx, chunks) = mpsc::channel(1);
            if let Some(chunk) = chunk {
                chunk_tx.try_send(chunk).unwrap();
            }
            let idle = || tokio::spawn(std::future::pending::<()>());
            let lane = DataLane {
                chunks,
                generation: 0,
                pump: idle(),
                sinks: idle(),
                tickets: idle(),
            };
            let session = Session {
                sender: sender.clone(),
                connected: Arc::new(AtomicBool::new(true)),
                close: CloseSlot::default(),
                seat: Seat::default(),
                policy: ClientPolicy::default(),
                request_timeout: Duration::from_secs(5),
                values: Default::default(),
                signals: SignalsManager::new(),
                heartbeat: None,
                transfers,
                low_priority: true,
                passives: None,
                max_passive: 0,
                faults: Default::default(),
            };
            let answers = Arc::new(LaneAnswers::default());
            let writer_answers = answers.clone();
            let handle = tokio::spawn(async move {
                // Keeps the file lane open for the run.
                let _chunk_tx = chunk_tx;
                let prelude = Bytes::from_static(PRELUDE);
                writer(
                    rx,
                    FrameLog(log, Some(prelude.clone())),
                    prelude,
                    idle(),
                    Activity::new(),
                    session,
                    lane,
                    writer_answers,
                    ClientInfo::new(0, "test".into(), ClientRole::Active, String::new()),
                )
                .await
            });
            Self {
                frames,
                answers,
                sender,
                handle,
            }
        }

        /// The first byte and the length of the next frame; the mark of the
        /// low-priority lane is `LANE_MARK`.
        async fn next(&mut self) -> (u8, usize) {
            match tokio::time::timeout(DEADLINE, self.frames.recv()).await {
                Ok(Some(Outgoing::Binary(frame))) => (frame[0], frame.len()),
                other => panic!("expected a frame, got {:?}", other.ok().flatten().is_some()),
            }
        }

        async fn assert_quiet(&mut self) {
            assert!(
                tokio::time::timeout(Duration::from_millis(100), self.frames.recv())
                    .await
                    .is_err(),
                "the writer sent a frame"
            );
        }

        async fn stop(self) {
            self.sender.close();
            tokio::time::timeout(DEADLINE, self.handle)
                .await
                .expect("the writer did not stop")
                .unwrap();
        }
    }

    /// The wire tag of `ServerHeader::LaneMark`.
    const LANE_MARK: u8 = 14;
    /// Larger than the merge limit, so every message is a frame of its own.
    const LARGE: usize = MERGE_LIMIT + 1;

    fn message(marker: u8, len: usize) -> SenderData {
        FastVec::Heap(vec![marker; len]).into()
    }

    /// Normal messages go first. The low-priority lane then sends while its
    /// unanswered bytes are below the window, each frame followed by a mark.
    #[test]
    fn the_low_lane_waits_for_the_normal_lane_and_for_its_window() {
        block_on(async {
            let (sender, rx) = MessageSender::new();
            let low = sender.lane(true);
            low.send(message(1, LARGE));
            low.send(message(2, LARGE));
            sender.send(message(9, 10));
            let mut run = WriterRun::start(sender, rx, 1024, None);

            assert_eq!(run.next().await, (9, 10));
            assert_eq!(run.next().await, (1, LARGE));
            assert_eq!(run.next().await, (LANE_MARK, 1));
            // A frame larger than the window fills it.
            run.assert_quiet().await;
            run.answers.answer();
            assert_eq!(run.next().await, (2, LARGE));
            assert_eq!(run.next().await, (LANE_MARK, 1));
            run.stop().await;
        });
    }

    /// Answers are counted, and an answer without an unanswered mark returns
    /// nothing to the window.
    #[test]
    fn surplus_lane_answers_are_ignored() {
        let answers = LaneAnswers::default();
        for _ in 0..3 {
            answers.answer();
        }
        assert_eq!(answers.take(), 3);
        assert_eq!(answers.take(), 0);

        let (_sender, rx) = MessageSender::new();
        let mut low = LowLane::new(rx.low, 100);
        low.answered(5);
        low.sent(60);
        low.sent(60);
        assert!(!low.has_room());
        low.answered(1);
        assert_eq!(low.in_flight, 60);
        assert!(low.has_room());
        low.answered(9);
        assert_eq!(low.in_flight, 0);
    }

    /// A normal lane that never empties holds the other lanes back for at
    /// most `STARVATION_GUARD` frames at a time.
    #[test]
    fn the_starvation_guard_lets_the_other_lanes_through() {
        block_on(async {
            for low_waits in [true, false] {
                let (sender, rx) = MessageSender::new();
                let count = 3 * STARVATION_GUARD;
                for marker in 0..count {
                    sender.send(message(100 + marker as u8, LARGE));
                }
                if low_waits {
                    sender.lane(true).send(message(1, LARGE));
                }
                let mut run = WriterRun::start(sender, rx, 1 << 20, Some(vec![2; 100]));

                let mut sent = 0..count;
                let mut normal = async |run: &mut WriterRun| {
                    for marker in sent.by_ref().take(STARVATION_GUARD) {
                        assert_eq!(run.next().await, (100 + marker as u8, LARGE));
                    }
                };
                normal(&mut run).await;
                // The two other lanes take turns, the low-priority lane first.
                if low_waits {
                    assert_eq!(run.next().await, (1, LARGE));
                    assert_eq!(run.next().await, (LANE_MARK, 1));
                    normal(&mut run).await;
                }
                assert_eq!(run.next().await, (2, 100));
                normal(&mut run).await;
                run.stop().await;
            }
        });
    }

    #[test]
    fn failed_sync_drops_only_that_client() {
        block_on(async {
            let sync: Arc<dyn SyncTrait> = Arc::new(FailFirstSync(AtomicUsize::new(0)));
            let (server, connector) =
                TestServer::memory_with(None, SignalsManager::new(), vec![sync]);

            server.transfers.register(ENDPOINT, Role::Send, 0);
            let mut rejected = connect(&connector);
            let closed = tokio::time::timeout(DEADLINE, rejected.frames.recv())
                .await
                .expect("the client whose sync failed was not dropped");
            assert!(closed.is_none(), "the rejected client received a frame");
            assert_eq!(
                rejected.close_reason().map(|close| close.code),
                Some(close::CLOSED_BY_SERVER)
            );
            assert!(server.released(), "pending states were not reset");
            assert!(!server.connected());
            // The failed client is not listed, and its seat is free.
            assert!(server.clients().is_empty());
            assert!(server.seat.lock().is_none());
            // Its transfers are detached with it.
            assert_eq!(
                server.send_transfer().err(),
                Some(TransferError::NotConnected)
            );

            let mut accepted = connect(&connector);
            let update = tokio::time::timeout(DEADLINE, accepted.frames.recv())
                .await
                .expect("the next client was not synchronized");
            assert!(matches!(update, Some(Outgoing::Binary(_))));
            assert!(server.connected());
            let clients = server.clients();
            assert_eq!(clients.len(), 1);
            assert_eq!(clients[0].role(), ClientRole::Active);
            server.stop().await;
        });
    }

    /// A client that takes over the connection gets it; the replaced one is
    /// told why it was closed.
    #[test]
    fn a_takeover_tells_the_replaced_client_why() {
        block_on(async {
            let (server, connector) = TestServer::memory(None);
            let mut first = connect(&connector);
            let synced = tokio::time::timeout(DEADLINE, first.frames.recv()).await;
            assert!(matches!(synced, Ok(Some(Outgoing::Binary(_)))));

            let mut second = connect(&connector);
            let closed = tokio::time::timeout(DEADLINE, first.closed())
                .await
                .expect("the replaced client stayed connected");
            assert_eq!(closed.map(|close| close.code), Some(close::REPLACED));
            let synced = tokio::time::timeout(DEADLINE, second.frames.recv()).await;
            assert!(matches!(synced, Ok(Some(Outgoing::Binary(_)))));
            assert!(server.connected());
            assert_eq!(second.close_reason(), None);
            server.stop().await;
        });
    }

    /// The first `count` messages of a frame, as their headers; none of them
    /// may carry a payload.
    fn headers(frame: &[u8], count: usize) -> Vec<ServerHeader> {
        let mut rest = frame;
        let mut headers = Vec::new();
        for _ in 0..count {
            let (header, after) = postcard::take_from_bytes::<ServerHeader>(rest).unwrap();
            rest = after;
            headers.push(header);
        }
        headers
    }

    /// A producer that checked the connection of the replaced client and
    /// queues its message only once the takeover has cleared the queue
    /// still comes after the new connection's role, transfer limits and
    /// heartbeat, which the client needs before any other message.
    #[test]
    fn a_late_producer_never_precedes_the_role_of_a_new_connection() {
        use crate::server_core::states::value::ValueStaticCore;
        block_on(async {
            let (server, connector) =
                TestServer::memory_with(Some(TEST_HEARTBEAT), SignalsManager::new(), Vec::new());
            let mut first = connect(&connector);
            let synced = tokio::time::timeout(DEADLINE, first.frames.recv()).await;
            assert!(matches!(synced, Ok(Some(Outgoing::Binary(_)))));

            let state = ValueStaticCore::new(
                "root.static".into(),
                77,
                1,
                Bytes::from_static(&[1]),
                server.sender.clone(),
                server.connected.clone(),
            );
            state.gap.arm();
            let producer = {
                let state = state.clone();
                std::thread::spawn(move || state.set(Bytes::from_static(&[2])).unwrap())
            };
            state.gap.reached.wait_async().await;
            server.faults.cleared.arm();
            let mut second = connect(&connector);
            server.faults.cleared.reached.wait_async().await;
            state.gap.release.set();
            producer.join().unwrap();
            server.faults.cleared.release.set();

            let Ok(Some(Outgoing::Binary(frame))) =
                tokio::time::timeout(DEADLINE, second.frames.recv()).await
            else {
                panic!("the new client got no frame");
            };
            let headers = headers(&frame, 3);
            assert!(
                matches!(
                    headers[..],
                    [
                        ServerHeader::Role(ClientRole::Active),
                        ServerHeader::TransferLimits(..),
                        ServerHeader::Heartbeat(_),
                    ]
                ),
                "the new client's first messages: {:?}",
                headers
                    .iter()
                    .map(std::mem::discriminant)
                    .collect::<Vec<_>>()
            );
            server.stop().await;
        });
    }

    /// With [`ClientPolicy::Reject`] the connected client keeps the
    /// connection and a newcomer is refused as busy; once the connected one
    /// leaves, the next newcomer gets in.
    #[test]
    fn the_reject_policy_keeps_the_connected_client() {
        block_on(async {
            let signals = SignalsManager::new();
            signals.set_register(LOGGING_ID, true, false);
            let (server, connector) =
                TestServer::memory_policy(ClientPolicy::Reject, signals.clone());
            let mut first = connect(&connector);
            let synced = tokio::time::timeout(DEADLINE, first.frames.recv()).await;
            assert!(matches!(synced, Ok(Some(Outgoing::Binary(_)))));

            let mut refused = connect(&connector);
            let closed = tokio::time::timeout(DEADLINE, refused.closed())
                .await
                .expect("the refused client was not closed");
            assert_eq!(closed.map(|close| close.code), Some(close::BUSY));
            assert!(server.connected());
            assert_eq!(first.close_reason(), None);
            let mut logged = false;
            let mut last = None;
            while let Some((id, message, _)) = signals.try_claim(last.take()) {
                logged |= String::from_utf8_lossy(&message).contains("another client");
                last = Some(id);
            }
            assert!(logged, "the refusal was not logged");

            // The connected client leaves; the next one is accepted.
            drop(first);
            assert!(until(DEADLINE, || !server.connected()).await);
            let mut next = connect(&connector);
            let synced = tokio::time::timeout(DEADLINE, next.frames.recv()).await;
            assert!(matches!(synced, Ok(Some(Outgoing::Binary(_)))));
            assert!(until(DEADLINE, || server.connected()).await);
            server.stop().await;
        });
    }

    /// Plays the connect-request callback for a test: each request the
    /// server raises is handed to the test, which answers it.
    struct Requests {
        requests: std::sync::mpsc::Receiver<Arc<Request>>,
        stop: Arc<AtomicBool>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl Requests {
        fn new(signals: &SignalsManager) -> Self {
            signals.set_register(ON_CONNECT_REQUEST_ID, true, false);
            let (sender, requests) = std::sync::mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            let (signals, stopped) = (signals.clone(), stop.clone());
            let worker = std::thread::spawn(move || {
                let mut last = None;
                while !stopped.load(Ordering::Acquire) {
                    let deadline = std::time::Instant::now() + Duration::from_millis(20);
                    if let Claim::Ready(id, ..) = signals.claim(last.take(), Some(deadline)) {
                        let request = signals
                            .attachment(id)
                            .and_then(|attachment| attachment.downcast::<Request>().ok());
                        if let Some(request) = request {
                            let _ = sender.send(request);
                        }
                        last = Some(id);
                    }
                }
                if let Some(id) = last {
                    signals.release(id);
                }
            });
            Self {
                requests,
                stop,
                worker: Some(worker),
            }
        }

        fn next(&self) -> Arc<Request> {
            self.requests
                .recv_timeout(DEADLINE)
                .expect("the server raised no connect request")
        }
    }

    impl Drop for Requests {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(worker) = self.worker.take() {
                worker.join().unwrap();
            }
        }
    }

    /// The next frame the client receives.
    async fn frame(client: &mut MemoryClient) -> Option<Outgoing> {
        tokio::time::timeout(DEADLINE, client.frames.recv())
            .await
            .expect("the client received no frame")
    }

    /// Whether `frame` is the notice of a pending connect request.
    fn is_pending_notice(frame: &Option<Outgoing>) -> bool {
        let Some(Outgoing::Binary(bytes)) = frame else {
            return false;
        };
        matches!(
            postcard::take_from_bytes::<ServerHeader>(bytes),
            Ok((ServerHeader::ConnectPending(millis), _)) if u128::from(millis) == REQUEST_TIMEOUT.as_millis()
        )
    }

    /// Connects a client and lets the callback accept it.
    async fn connect_accepted(connector: &MemoryConnector, requests: &Requests) -> MemoryClient {
        let mut client = connect(connector);
        assert!(is_pending_notice(&frame(&mut client).await));
        let request = requests.next();
        assert!(request.is_pending());
        request.answer(true);
        assert!(matches!(
            frame(&mut client).await,
            Some(Outgoing::Binary(_))
        ));
        client
    }

    /// An accepting callback lets every client in, also against the
    /// `Reject` policy it overrides; the replaced client learns why.
    #[test]
    fn an_accepted_connect_request_takes_over_the_connection() {
        block_on(async {
            let signals = SignalsManager::new();
            let requests = Requests::new(&signals);
            let (server, connector) = TestServer::memory_policy(ClientPolicy::Reject, signals);
            let mut first = connect_accepted(&connector, &requests).await;
            assert!(until(DEADLINE, || server.connected()).await);

            let _second = connect_accepted(&connector, &requests).await;
            let closed = tokio::time::timeout(DEADLINE, first.closed())
                .await
                .unwrap();
            assert_eq!(closed.map(|close| close.code), Some(close::REPLACED));
            assert!(until(DEADLINE, || server.connected()).await);
            server.stop().await;
        });
    }

    /// A refused client is closed with the reason; the connected client
    /// stays.
    #[test]
    fn a_refused_connect_request_keeps_the_connected_client() {
        block_on(async {
            let signals = SignalsManager::new();
            let requests = Requests::new(&signals);
            let (server, connector) = TestServer::memory_policy(ClientPolicy::Replace, signals);
            let first = connect_accepted(&connector, &requests).await;

            let mut refused = connect(&connector);
            requests.next().answer(false);
            let closed = tokio::time::timeout(DEADLINE, refused.closed())
                .await
                .unwrap();
            assert_eq!(closed.map(|close| close.code), Some(close::REFUSED));
            assert!(server.connected());
            assert_eq!(first.close_reason(), None);
            server.stop().await;
        });
    }

    /// A request nobody answers in time is refused; the late answer is
    /// ignored.
    #[test]
    fn an_unanswered_connect_request_is_refused_in_time() {
        block_on(async {
            let signals = SignalsManager::new();
            let requests = Requests::new(&signals);
            let (server, connector) = TestServer::memory_policy(ClientPolicy::Replace, signals);
            let first = connect_accepted(&connector, &requests).await;

            let mut late = connect(&connector);
            let request = requests.next();
            let started = Instant::now();
            let closed = tokio::time::timeout(DEADLINE, late.closed()).await.unwrap();
            assert!(started.elapsed() < REQUEST_TIMEOUT + Duration::from_secs(1));
            assert_eq!(closed.map(|close| close.code), Some(close::REFUSED));
            assert!(!request.is_pending());
            request.answer(true);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(server.connected());
            assert_eq!(first.close_reason(), None);
            server.stop().await;
        });
    }

    /// A client that leaves while its request is decided ends the request;
    /// an answer given afterwards does not disturb the connected client.
    #[test]
    fn a_client_that_leaves_ends_its_connect_request() {
        block_on(async {
            let signals = SignalsManager::new();
            let requests = Requests::new(&signals);
            let (server, connector) = TestServer::memory_policy(ClientPolicy::Replace, signals);
            let first = connect_accepted(&connector, &requests).await;

            let leaving = connect(&connector);
            let request = requests.next();
            drop(leaving);
            assert!(until(DEADLINE, || !request.is_pending()).await);
            request.answer(true);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(server.connected());
            assert_eq!(first.close_reason(), None);
            server.stop().await;
        });
    }

    /// A waiting client must send nothing: one that sends messages is
    /// refused, and its request ends.
    #[test]
    fn a_waiting_client_that_sends_messages_is_refused() {
        block_on(async {
            let signals = SignalsManager::new();
            let requests = Requests::new(&signals);
            let (server, connector) = TestServer::memory_policy(ClientPolicy::Replace, signals);
            let first = connect_accepted(&connector, &requests).await;

            let mut waiting = connect(&connector);
            let request = requests.next();
            let ack = postcard::to_stdvec(&ClientHeader::Ack(1)).unwrap();
            waiting.send.send(Incoming::Binary(ack.into())).unwrap();
            let closed = tokio::time::timeout(DEADLINE, waiting.closed())
                .await
                .unwrap();
            assert_eq!(closed.map(|close| close.code), Some(close::REFUSED));
            assert!(!request.is_pending());
            request.answer(true);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(server.connected());
            assert_eq!(first.close_reason(), None);
            server.stop().await;
        });
    }

    /// A client that leaves while it waits for its turn is never raised to
    /// the callback.
    #[test]
    fn a_client_that_leaves_before_its_turn_is_not_raised() {
        block_on(async {
            let signals = SignalsManager::new();
            let requests = Requests::new(&signals);
            let (server, connector) = TestServer::memory_policy(ClientPolicy::Replace, signals);
            let _first = connect_accepted(&connector, &requests).await;

            let mut second = connect(&connector);
            let request = requests.next();
            let mut third = connect(&connector);
            assert!(is_pending_notice(&frame(&mut third).await));
            drop(third);
            // The server notices the departure while the second is decided.
            tokio::time::sleep(Duration::from_millis(100)).await;
            request.answer(false);
            let closed = tokio::time::timeout(DEADLINE, second.closed())
                .await
                .unwrap();
            assert_eq!(closed.map(|close| close.code), Some(close::REFUSED));
            assert!(
                requests
                    .requests
                    .recv_timeout(Duration::from_millis(300))
                    .is_err(),
                "a request was raised for a client that had left"
            );
            assert!(server.connected());
            server.stop().await;
        });
    }

    /// A timeout too long for the clock still lets the callback decide.
    #[test]
    fn a_huge_connect_request_timeout_does_not_break_the_decision() {
        block_on(async {
            let signals = SignalsManager::new();
            let requests = Requests::new(&signals);
            let (server, connector) =
                TestServer::memory_admission(ClientPolicy::Replace, Duration::MAX, signals);
            let mut client = connect(&connector);
            // The notice carries the longest time it can express.
            let notice = frame(&mut client).await;
            let Some(Outgoing::Binary(bytes)) = &notice else {
                panic!("the client received no notice");
            };
            assert!(matches!(
                postcard::take_from_bytes::<ServerHeader>(bytes),
                Ok((ServerHeader::ConnectPending(u32::MAX), _))
            ));
            requests.next().answer(true);
            assert!(matches!(
                frame(&mut client).await,
                Some(Outgoing::Binary(_))
            ));
            assert!(until(DEADLINE, || server.connected()).await);
            server.stop().await;
        });
    }

    /// Requests are decided one at a time: the next one is raised only once
    /// the previous one has been decided.
    #[test]
    fn connect_requests_are_decided_one_at_a_time() {
        block_on(async {
            let signals = SignalsManager::new();
            let requests = Requests::new(&signals);
            let (server, connector) = TestServer::memory_policy(ClientPolicy::Replace, signals);
            let _first = connect_accepted(&connector, &requests).await;

            let mut second = connect(&connector);
            let mut third = connect(&connector);
            // Both learn at once that they wait.
            assert!(is_pending_notice(&frame(&mut second).await));
            assert!(is_pending_notice(&frame(&mut third).await));
            let request = requests.next();
            assert!(
                requests
                    .requests
                    .recv_timeout(Duration::from_millis(200))
                    .is_err(),
                "a second request was raised before the first was decided"
            );
            request.answer(false);
            requests.next().answer(false);
            for client in [&mut second, &mut third] {
                let closed = tokio::time::timeout(DEADLINE, client.closed())
                    .await
                    .unwrap();
                assert_eq!(closed.map(|close| close.code), Some(close::REFUSED));
            }
            assert!(server.connected());
            server.stop().await;
        });
    }

    /// Stays in the sync of a connection until it is released.
    struct HeldSync {
        entered: AtomicBool,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl SyncTrait for HeldSync {
        fn sync(&self) -> Result<(), ()> {
            self.entered.store(true, Ordering::Release);
            self.release.lock().recv_timeout(DEADLINE).map_err(|_| ())
        }
    }

    #[test]
    fn a_transfer_sent_during_the_initial_sync_is_offered_after_it() {
        use crate::protocol::file_transfer::TransferFrame;

        block_on(async {
            let (release, released) = std::sync::mpsc::channel();
            let sync = Arc::new(HeldSync {
                entered: AtomicBool::new(false),
                release: Mutex::new(released),
            });
            let (server, connector) =
                TestServer::memory_with(None, SignalsManager::new(), vec![sync.clone()]);
            server.transfers.register(ENDPOINT, Role::Send, 0);
            let limits = TransferProfile::Responsive.limits();
            server.transfers.set_limits(limits);
            let mut client = connect(&connector);
            assert!(
                until(DEADLINE, || sync.entered.load(Ordering::Acquire)).await,
                "the client was not accepted"
            );

            // The connection is published while its state is still queued;
            // a transfer can be sent from then on.
            assert!(server.connected());
            let sent = server.send_transfer();
            assert!(sent.is_ok(), "{:?}", sent.err());
            release.send(()).unwrap();

            // The client gets the transfer limits first and the offer after
            // the state.
            let mut received = Vec::new();
            let mut headers = Vec::new();
            while headers.len() < 3 {
                let frame = tokio::time::timeout(DEADLINE, client.frames.recv())
                    .await
                    .expect("the client was not synchronized");
                let Some(Outgoing::Binary(frame)) = frame else {
                    panic!("the connection ended");
                };
                received.extend_from_slice(&frame);
                let mut rest = &received[..];
                headers.clear();
                while let Ok((header, after)) = postcard::take_from_bytes::<ServerHeader>(rest) {
                    rest = match header {
                        ServerHeader::Transfer(_, _, len) => &after[len as usize..],
                        _ => after,
                    };
                    headers.push(header);
                }
            }
            assert!(matches!(headers[0], ServerHeader::Role(ClientRole::Active)));
            assert!(matches!(
                headers[1],
                ServerHeader::TransferLimits(window, chunk)
                    if u64::from(window) == limits.window && chunk as usize == limits.chunk
            ));
            assert!(matches!(headers[2], ServerHeader::Update(_)));
            assert!(matches!(
                headers[3],
                ServerHeader::Transfer(ENDPOINT, TransferFrame::Offer { .. }, _)
            ));
            server.stop().await;
        });
    }

    #[test]
    fn heartbeat_disconnects_a_client_that_stops_reading() {
        block_on(async {
            let (server, connector) = TestServer::memory(Some(TEST_HEARTBEAT));
            // The client never answers a ping.
            let _client = connect(&connector);
            let connected_at = Instant::now();
            assert!(
                until(DEADLINE, || server.connected()).await,
                "the client was not accepted"
            );

            assert!(
                until(DEADLINE, || !server.connected()).await,
                "the silent client was not disconnected"
            );
            assert!(
                connected_at.elapsed() >= TEST_HEARTBEAT.timeout / 2,
                "the client was disconnected before the timeout"
            );
            // The states are released right after the connection is reported
            // as gone, so wait for it.
            assert!(
                until(DEADLINE, || server.released()).await,
                "pending states were not released"
            );
            server.stop().await;
        });
    }

    #[cfg(feature = "server")]
    #[test]
    fn heartbeat_disconnect_drops_pending_client_changes() {
        block_on(async {
            const STATE_ID: u64 = 100;
            let signals = SignalsManager::new();
            signals.set_register(STATE_ID, true, false);
            let (server, connector) =
                TestServer::memory_with(Some(TEST_HEARTBEAT), signals.clone(), Vec::new());
            let _client = connect(&connector);
            assert!(
                until(DEADLINE, || server.connected()).await,
                "the client was not accepted"
            );

            // A change from this client that no callback has taken yet.
            signals.set(STATE_ID, Bytes::from_static(b"stale"));
            assert!(
                until(DEADLINE, || !server.connected()).await,
                "the silent client was not disconnected"
            );

            assert!(
                signals.try_claim(None).is_none(),
                "a change from the expired connection is still pending"
            );
            server.stop().await;
        });
    }

    #[test]
    fn heartbeat_keeps_a_client_that_answers_pings() {
        block_on(async {
            let (server, connector) = TestServer::memory(Some(TEST_HEARTBEAT));
            let mut client = connect(&connector);
            assert!(
                until(DEADLINE, || server.connected()).await,
                "the client was not accepted"
            );

            // The client answers every ping, as a WebSocket peer does, and
            // sends nothing else.
            let pings = Arc::new(AtomicUsize::new(0));
            let reader = tokio::spawn({
                let pings = pings.clone();
                async move {
                    while let Some(frame) = client.frames.recv().await {
                        if matches!(frame, Outgoing::Ping) {
                            pings.fetch_add(1, Ordering::Relaxed);
                            let _ = client.send.send(Incoming::KeepAlive);
                        }
                    }
                }
            });
            tokio::time::sleep(TEST_HEARTBEAT.timeout * 3).await;

            assert!(server.connected(), "a responsive client was disconnected");
            assert!(!server.released(), "pending states were reset");
            assert!(
                pings.load(Ordering::Relaxed) >= 3,
                "the server did not ping the client"
            );
            reader.abort();
            server.stop().await;
        });
    }

    /// The headers of a frame of messages without payloads.
    fn headers_of(frame: &[u8]) -> Vec<ServerHeader> {
        let mut headers = Vec::new();
        let mut rest = frame;
        while let Ok((header, after)) = postcard::take_from_bytes::<ServerHeader>(rest) {
            headers.push(header);
            rest = after;
        }
        headers
    }

    /// The headers of every frame of messages, with the time it arrived.
    type Received = Arc<Mutex<Vec<(Instant, Vec<ServerHeader>)>>>;

    /// Answers the server's pings, as a WebSocket peer does, and records the
    /// frames of messages.
    fn answer_pings(mut client: MemoryClient) -> (JoinHandle<()>, Received) {
        let received = Arc::new(Mutex::new(Vec::new()));
        let reader = tokio::spawn({
            let received = received.clone();
            async move {
                while let Some(frame) = client.frames.recv().await {
                    match frame {
                        Outgoing::Ping => {
                            let _ = client.send.send(Incoming::KeepAlive);
                        }
                        Outgoing::Binary(frame) => {
                            received.lock().push((Instant::now(), headers_of(&frame)));
                        }
                    }
                }
            }
        });
        (reader, received)
    }

    fn is_keep_alive(headers: &[ServerHeader]) -> bool {
        matches!(headers, [ServerHeader::KeepAlive])
    }

    #[test]
    fn heartbeat_keeps_an_idle_client_hearing_from_the_server() {
        block_on(async {
            let (server, connector) = TestServer::memory(Some(TEST_HEARTBEAT));
            let client = connect(&connector);
            assert!(
                until(DEADLINE, || server.connected()).await,
                "the client was not accepted"
            );
            let (reader, received) = answer_pings(client);
            tokio::time::sleep(TEST_HEARTBEAT.timeout * 3).await;
            reader.abort();

            let received = std::mem::take(&mut *received.lock());
            let headers: Vec<_> = received.iter().flat_map(|(_, headers)| headers).collect();
            assert!(
                matches!(
                    headers[..3],
                    [
                        ServerHeader::Role(ClientRole::Active),
                        ServerHeader::TransferLimits(..),
                        ServerHeader::Heartbeat(400)
                    ]
                ),
                "the client was not told the timeout first"
            );
            let keep_alives = received.iter().filter(|(_, h)| is_keep_alive(h)).count();
            assert!(keep_alives >= 3, "only {keep_alives} keep-alive messages");
            for pair in received.windows(2) {
                let gap = pair[1].0 - pair[0].0;
                assert!(
                    gap < TEST_HEARTBEAT.timeout,
                    "the client heard nothing for {gap:?}"
                );
            }
            server.stop().await;
        });
    }

    #[test]
    fn a_busy_connection_sends_no_keep_alive() {
        block_on(async {
            let (server, connector) = TestServer::memory(Some(TEST_HEARTBEAT));
            let client = connect(&connector);
            assert!(
                until(DEADLINE, || server.connected()).await,
                "the client was not accepted"
            );
            let (reader, received) = answer_pings(client);
            let busy_until = Instant::now() + TEST_HEARTBEAT.timeout * 3;
            while Instant::now() < busy_until {
                server
                    .sender
                    .send(serialize(&ServerHeader::Update(0.0)).unwrap());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            reader.abort();

            // About twelve intervals passed; a scheduling hiccup may leave
            // one of them without a message.
            let received = std::mem::take(&mut *received.lock());
            let keep_alives = received.iter().filter(|(_, h)| is_keep_alive(h)).count();
            assert!(keep_alives <= 2, "{keep_alives} keep-alive messages");
            server.stop().await;
        });
    }

    #[test]
    fn disabled_heartbeat_neither_pings_nor_disconnects_a_silent_client() {
        block_on(async {
            let (server, connector) = TestServer::memory(None);
            let mut client = connect(&connector);
            assert!(
                until(DEADLINE, || server.connected()).await,
                "the client was not accepted"
            );

            // The client sends nothing after the handshake.
            let quiet = Instant::now() + TEST_HEARTBEAT.timeout * 2;
            while let Ok(frame) = timeout_at(quiet, client.frames.recv()).await {
                let Some(frame) = frame else {
                    panic!("the server closed the connection");
                };
                match frame {
                    Outgoing::Ping => panic!("a disabled heartbeat pinged the client"),
                    Outgoing::Binary(frame) => {
                        for header in headers_of(&frame) {
                            assert!(
                                !matches!(
                                    header,
                                    ServerHeader::Heartbeat(_) | ServerHeader::KeepAlive
                                ),
                                "a disabled heartbeat reached the client"
                            );
                        }
                    }
                }
            }

            assert!(server.connected(), "a silent client was disconnected");
            assert!(!server.released(), "pending states were reset");
            server.stop().await;
        });
    }

    /// Needs a real socket, whose send waits for buffer space.
    #[test]
    fn heartbeat_ends_a_send_to_a_client_that_stops_reading() {
        if crate::test_support::isolated() {
            return;
        }
        block_on(async {
            let (server, addr) = TestServer::tcp(Some(TEST_HEARTBEAT)).await;
            // A small receive buffer fills the socket buffers sooner, so the
            // server's send waits for space the client never frees.
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.set_recv_buffer_size(4096).unwrap();
            let stream = socket.connect(addr).await.unwrap();
            let (mut client, _) = tokio_tungstenite::client_async(format!("ws://{addr}"), stream)
                .await
                .unwrap();
            client
                .send(Message::Binary(handshake().into()))
                .await
                .unwrap();
            assert!(
                until(DEADLINE, || server.connected()).await,
                "the client was not accepted"
            );

            for _ in 0..32 {
                server.sender.send(FastVec::Heap(vec![0; 1 << 20]));
            }

            assert!(
                until(DEADLINE, || !server.connected()).await,
                "the blocked send to the silent client did not end"
            );
            // The states are released right after the connection is reported
            // as gone, so wait for it.
            assert!(
                until(DEADLINE, || server.released()).await,
                "pending states were not released"
            );
            drop(client);
            server.stop().await;
        });
    }

    /// Opens an in-memory connection and sends each of `frames` as a frame.
    fn connect_frames(connector: &MemoryConnector, frames: &[Vec<u8>]) -> MemoryClient {
        let client = connector.connect().unwrap();
        for frame in frames {
            client
                .send
                .send(Incoming::Binary(frame.clone().into()))
                .unwrap();
        }
        client
    }

    /// The granted role is the first message of an accepted connection,
    /// before the synchronization.
    #[test]
    fn the_first_message_of_an_accepted_connection_is_the_granted_role() {
        block_on(async {
            let (server, connector) = TestServer::memory(None);
            let mut client = connect(&connector);
            let Some(Outgoing::Binary(bytes)) = frame(&mut client).await else {
                panic!("the client received no message");
            };
            let (header, _) = postcard::take_from_bytes::<ServerHeader>(&bytes).unwrap();
            assert!(matches!(header, ServerHeader::Role(ClientRole::Active)));
            server.stop().await;
        });
    }

    /// No passive client is admitted yet: a client asking for the passive
    /// role is refused as full, and an active client still connects.
    #[test]
    fn a_passive_client_is_refused_as_full() {
        block_on(async {
            let (server, connector) = TestServer::memory(None);
            let viewer = handshake_as(ClientRole::Passive, "viewer");
            let mut passive = connect_frames(&connector, &[viewer]);
            let closed = tokio::time::timeout(DEADLINE, passive.closed())
                .await
                .expect("the passive client was not closed");
            assert_eq!(closed.map(|close| close.code), Some(close::FULL));
            assert!(!server.connected());

            let mut active = connect(&connector);
            assert!(matches!(
                frame(&mut active).await,
                Some(Outgoing::Binary(_))
            ));
            assert!(until(DEADLINE, || server.connected()).await);
            server.stop().await;
        });
    }

    /// The connect-request callback sees the role asked for and the
    /// description; approval does not lift the limit of passive clients.
    #[test]
    fn an_approved_passive_client_is_still_refused_as_full() {
        block_on(async {
            let signals = SignalsManager::new();
            let requests = Requests::new(&signals);
            let (server, connector) = TestServer::memory_policy(ClientPolicy::Replace, signals);
            let viewer = handshake_as(ClientRole::Passive, "a viewer 🦀");
            let mut passive = connect_frames(&connector, &[viewer]);
            let request = requests.next();
            assert_eq!(request.role(), ClientRole::Passive);
            assert_eq!(request.description(), "a viewer 🦀");
            request.answer(true);
            let closed = tokio::time::timeout(DEADLINE, passive.closed())
                .await
                .expect("the passive client was not closed");
            assert_eq!(closed.map(|close| close.code), Some(close::FULL));
            assert!(!server.connected());

            let active = connect(&connector);
            let request = requests.next();
            assert_eq!(request.role(), ClientRole::Active);
            assert_eq!(request.description(), "");
            request.answer(true);
            assert!(until(DEADLINE, || server.connected()).await);
            drop(active);
            server.stop().await;
        });
    }

    /// A client of protocol 7 sends its handshake without a role; it is still
    /// told that the protocols differ.
    #[test]
    fn a_handshake_of_another_protocol_without_a_join_is_told_the_mismatch() {
        block_on(async {
            let (server, connector) = TestServer::memory(None);
            let handshake = postcard::to_stdvec(&ClientHeader::Handshake(7, None, None)).unwrap();
            let mut old = connect_frames(&connector, &[handshake]);
            let closed = tokio::time::timeout(DEADLINE, old.closed()).await.unwrap();
            assert_eq!(
                closed.map(|close| close.code),
                Some(close::PROTOCOL_MISMATCH)
            );
            server.stop().await;
        });
    }

    /// The role must come in the handshake's frame: a handshake alone is
    /// dropped at once, also when the role follows in a second frame.
    #[test]
    fn a_handshake_without_a_join_in_its_frame_is_dropped_at_once() {
        block_on(async {
            let (server, connector) = TestServer::memory(None);
            let handshake =
                postcard::to_stdvec(&ClientHeader::Handshake(PROTOCOL_VERSION, None, None))
                    .unwrap();
            let join = postcard::to_stdvec(&ClientHeader::Join(ClientRole::Active, 0)).unwrap();
            for frames in [vec![handshake.clone()], vec![handshake, join]] {
                let start = std::time::Instant::now();
                let mut client = connect_frames(&connector, &frames);
                let closed = tokio::time::timeout(DEADLINE, client.closed())
                    .await
                    .expect("the client was not dropped");
                assert!(closed.is_none(), "{closed:?}");
                assert!(
                    start.elapsed() < Duration::from_secs(1),
                    "the server waited {:?} for the role",
                    start.elapsed()
                );
                assert!(!server.connected());
            }
            server.stop().await;
        });
    }

    /// A description of up to 128 bytes is accepted; a longer one, or one
    /// that is not UTF-8, is refused.
    #[test]
    fn a_description_over_the_limit_is_refused() {
        block_on(async {
            let (server, connector) = TestServer::memory(None);
            let long = "x".repeat(MAX_DESCRIPTION + 1);
            let mut refused =
                connect_frames(&connector, &[handshake_as(ClientRole::Active, &long)]);
            let closed = tokio::time::timeout(DEADLINE, refused.closed())
                .await
                .unwrap()
                .expect("the client was refused without a reason");
            assert_eq!(closed.code, close::REFUSED);
            assert!(
                closed.reason.contains("longer than 128 bytes"),
                "{closed:?}"
            );

            let mut invalid =
                postcard::to_stdvec(&ClientHeader::Handshake(PROTOCOL_VERSION, None, None))
                    .unwrap();
            invalid
                .extend(postcard::to_stdvec(&ClientHeader::Join(ClientRole::Active, 2)).unwrap());
            invalid.extend([0xff, 0xfe]);
            let mut refused = connect_frames(&connector, &[invalid]);
            let closed = tokio::time::timeout(DEADLINE, refused.closed())
                .await
                .unwrap();
            assert_eq!(closed.map(|close| close.code), Some(close::REFUSED));
            assert!(!server.connected());

            let longest = "x".repeat(MAX_DESCRIPTION);
            let mut accepted =
                connect_frames(&connector, &[handshake_as(ClientRole::Active, &longest)]);
            assert!(matches!(
                frame(&mut accepted).await,
                Some(Outgoing::Binary(_))
            ));
            assert!(until(DEADLINE, || server.connected()).await);
            server.stop().await;
        });
    }
}

#[cfg(test)]
mod handshake_tests {
    use super::*;

    #[test]
    fn required_handshake_fields_reject_missing_or_wrong_credentials() {
        let settings = Handshake {
            version: Some(17),
            token: Some("secret".into()),
            origins: Default::default(),
        };
        let (protocol_code, version_code, token_code) = (
            close::PROTOCOL_MISMATCH,
            close::VERSION_MISMATCH,
            close::TOKEN_REJECTED,
        );
        for (protocol, version, token, code, diagnostic) in [
            (
                0,
                Some(17),
                Some("secret"),
                protocol_code,
                "protocol version",
            ),
            (
                PROTOCOL_VERSION + 1,
                Some(17),
                Some("secret"),
                protocol_code,
                "protocol version",
            ),
            (
                PROTOCOL_VERSION,
                None,
                Some("secret"),
                version_code,
                "version missing",
            ),
            (
                PROTOCOL_VERSION,
                Some(18),
                Some("secret"),
                version_code,
                "wrong version",
            ),
            (
                PROTOCOL_VERSION,
                Some(17),
                None,
                token_code,
                "token missing",
            ),
            (
                PROTOCOL_VERSION,
                Some(17),
                Some("wrong"),
                token_code,
                "wrong token",
            ),
            (
                PROTOCOL_VERSION,
                Some(17),
                Some("secre"),
                token_code,
                "wrong token",
            ),
            (
                PROTOCOL_VERSION,
                Some(17),
                Some("secrets"),
                token_code,
                "wrong token",
            ),
            (
                PROTOCOL_VERSION,
                Some(17),
                Some(""),
                token_code,
                "wrong token",
            ),
            // The token is checked first: without it, a wrong or missing
            // version is not reported.
            (
                PROTOCOL_VERSION,
                Some(18),
                Some("wrong"),
                token_code,
                "wrong token",
            ),
            (PROTOCOL_VERSION, None, None, token_code, "token missing"),
        ] {
            let refusal = check_handshake(&settings, protocol, version, token.map(str::to_owned))
                .err()
                .unwrap();
            assert_eq!(refusal.close.code, code, "{}", refusal.log);
            assert!(refusal.log.contains(diagnostic), "{}", refusal.log);
            // The client is told why, but not what the server expects.
            let told = &refusal.close.reason;
            assert!(!told.is_empty());
            if code != protocol_code {
                assert!(!told.contains("17") && !told.contains("secret"), "{told}");
            }
            assert!(
                check_handshake(&settings, PROTOCOL_VERSION, Some(17), Some("secret".into()))
                    .is_ok()
            );
        }
    }
}
