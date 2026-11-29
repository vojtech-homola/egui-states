//! The transfer engine of one peer.
//!
//! The engine keeps every endpoint of the peer and the one unfinished
//! transfer each may have. Handles, offers and the connection's reader call
//! into it from any thread: every call takes the lock, updates the state,
//! sends control frames into the state lane and wakes the pump. Control frames
//! are sent while the lock is held, so their order on the wire matches the
//! order of the changes.
//!
//! Two pieces run inside the connection instead: the pump, which reads the
//! data of the head transfer and pushes chunks into the data lane, and, on
//! native peers, the writer of file sinks. Both are tied to the generation of
//! the connection that started them, so a reconnect never mixes transfers.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use bytes::Bytes;
use parking_lot::{Condvar, Mutex};
use tokio::sync::{Notify, mpsc};

use crate::file_transfer::shared::TransferShared;
use crate::file_transfer::sink::Sink;
use crate::file_transfer::source::Source;
use crate::file_transfer::view::{self, EndpointView};
use crate::file_transfer::{TransferError, TransferLimits, TransferStatus, names};
use crate::protocol::file_transfer::{
    AcceptMode, OfferBody, RejectKind, TransferFrame, decode_offer, encode_client, encode_offer,
    encode_server,
};
use crate::protocol::{VALUE_MAX_SIZE, cut_failure_message};

/// Sends one encoded message into the state lane of the connection.
pub(crate) type StateLane = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// Asks the egui client to repaint, after the delay if one is given.
pub(crate) type Repaint = Arc<dyn Fn(Option<Duration>) + Send + Sync>;

/// Receives the engine's events, outside the engine's lock.
pub(crate) type EventHook = Arc<dyn Fn(EngineEvent) + Send + Sync>;

/// Starts a browser download, outside the engine's lock.
pub(crate) type TicketHook = Arc<dyn Fn(BrowserDownload) + Send + Sync>;

/// A file the browser should fetch from the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BrowserDownload {
    /// The ticket, as the 32 hex digits of the download path.
    pub(crate) ticket: String,
    /// The name the browser saves the file under.
    pub(crate) name: String,
}

/// The path of a browser download below the server's root.
#[cfg_attr(
    not(any(feature = "server", feature = "python", target_arch = "wasm32")),
    allow(dead_code)
)]
pub(crate) const DOWNLOAD_PATH: &str = "/egui-states/transfer/";

/// Which peer the engine runs on; it decides how frames are encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    Server,
    Client,
}

/// What this peer does on an endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Send,
    Receive,
}

pub(crate) enum EngineEvent {
    /// An offer waits on a receiving endpoint.
    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    Offer { endpoint: u64 },
    /// A transfer the application holds a handle for has finished.
    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    Finished {
        endpoint: u64,
        handle: Arc<TransferShared>,
    },
}

pub(crate) struct Inner {
    side: Side,
    state: Mutex<State>,
    /// Signalled when an endpoint becomes free or the connection ends.
    free: Condvar,
    /// Wakes the pump.
    pump: Notify,
    /// Wakes the writer of file sinks.
    #[cfg(not(target_arch = "wasm32"))]
    sinks: Notify,
    repaint: Option<Repaint>,
    events: OnceLock<EventHook>,
    tickets: OnceLock<TicketHook>,
    this: Weak<Inner>,
}

/// The transfer engine of one peer; cheap to clone.
#[derive(Clone)]
pub(crate) struct Engine(Arc<Inner>);

struct State {
    connection: Option<Connection>,
    generation: u64,
    endpoints: HashMap<u64, Endpoint>,
    /// Accepted outgoing transfers in the order they were accepted. Only the
    /// head sends data.
    queue: VecDeque<(u64, u32)>,
    next_key: u64,
    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    next_waiter: u64,
    /// The window and chunk of new transfers.
    limits: TransferLimits,
}

struct Connection {
    lane: StateLane,
    generation: u64,
}

/// The chunks of one transfer that [`Engine::sink_worker`] took to write
/// in one blocking call.
#[cfg(not(target_arch = "wasm32"))]
struct SinkJob {
    endpoint: u64,
    serial: u32,
    /// The transfer itself: the other peer chooses the serial and may use it
    /// again while the batch is written.
    shared: Arc<TransferShared>,
    single: bool,
    len: u64,
}

/// What a [`SinkJob`] writes, and the sink it goes to.
#[cfg(not(target_arch = "wasm32"))]
struct SinkBatch {
    sink: Box<crate::file_transfer::fs::FileSink>,
    chunks: Vec<Bytes>,
    /// Whether the batch ends the data.
    finishing: bool,
}

/// A sink after a batch, with what writing it came to.
#[cfg(not(target_arch = "wasm32"))]
type SinkWritten = (Box<crate::file_transfer::fs::FileSink>, std::io::Result<()>);

#[cfg(not(target_arch = "wasm32"))]
impl SinkBatch {
    /// Writes the chunks; this blocks on the disk.
    fn write(mut self) -> SinkWritten {
        let mut result = Ok(());
        for data in &self.chunks {
            result = self.sink.write(data);
            if result.is_err() {
                break;
            }
        }
        if result.is_ok() && self.finishing {
            result = self.sink.finish();
        }
        (self.sink, result)
    }
}

/// Bytes the sink worker writes in one blocking call.
#[cfg(not(target_arch = "wasm32"))]
const SINK_BATCH: usize = 1024 * 1024;

struct Endpoint {
    role: Role,
    meta_type: u32,
    /// Whether a receiver takes the offers; without one, offers are rejected
    /// at once.
    has_receiver: bool,
    next_serial: u32,
    current: Option<Transfer>,
    /// A send whose files are still being picked.
    reserved: Option<Arc<TransferShared>>,
    last: Option<Arc<TransferShared>>,
    /// What a client endpoint shows; `None` on a server.
    view: Option<Arc<EndpointView>>,
    /// Threads waiting for the endpoint to become free, in call order.
    waiters: VecDeque<u64>,
    /// Accepts every offer and drops the data, for benchmarks.
    #[cfg(any(test, feature = "bench"))]
    discard: bool,
}

impl Endpoint {
    fn is_busy(&self) -> bool {
        self.current.is_some() || self.reserved.is_some()
    }

    /// Makes `shared` the last transfer the application has a handle for,
    /// unless it already has one for a later transfer: an offer answered
    /// late does not hide what came after it.
    fn show(&mut self, shared: &Arc<TransferShared>) {
        if self.last.as_ref().is_none_or(|last| last.key <= shared.key) {
            self.last = Some(shared.clone());
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Offered, not answered yet.
    Offered,
    /// Sender: accepted, in the queue.
    Sending,
    /// Sender: the last chunk is out, waiting for the receiver's `Finished`.
    AwaitFinish,
    /// Receiver: accepted, taking chunks.
    Receiving,
    /// Sender: accepted as browser downloads over HTTP.
    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    Http,
}

struct Transfer {
    serial: u32,
    shared: Arc<TransferShared>,
    phase: Phase,
    body: OfferBody,
    meta: Bytes,
    total: u64,
    /// Whether the application holds a handle; only then a finished event
    /// is reported.
    exposed: bool,
    /// Receiver: whether the offer was handed to the application.
    taken: bool,
    // Sender.
    /// `None` while the pump reads from it.
    source: Option<Source>,
    credit: u64,
    sent: u64,
    // Receiver.
    sink: Option<Sink>,
    received: u64,
    consumed: u64,
    /// The window of credit, fixed when the offer arrives.
    window: u64,
    /// Whether the last chunk has arrived.
    closed: bool,
    /// Chunks waiting for the sink worker. They are part of the transfer, so
    /// they never exceed its credit and are freed when it ends.
    #[cfg(not(target_arch = "wasm32"))]
    pending: VecDeque<Bytes>,
    /// Sender, browser downloads: the tickets and the next file.
    #[cfg(any(feature = "server", feature = "python"))]
    http: Option<http::HttpState>,
}

impl Transfer {
    /// Receiver: the bytes the sender may have sent so far. Credit goes back
    /// as the sink consumes, so this is always a window past the consumed
    /// bytes.
    fn granted(&self) -> u64 {
        (self.consumed + self.window).min(self.total)
    }

    fn new(
        serial: u32,
        shared: Arc<TransferShared>,
        body: OfferBody,
        meta: Bytes,
        window: u64,
    ) -> Self {
        let total = body.files.iter().map(|file| file.size).sum();
        Self {
            serial,
            shared,
            phase: Phase::Offered,
            body,
            meta,
            total,
            exposed: false,
            taken: false,
            source: None,
            credit: 0,
            sent: 0,
            sink: None,
            received: 0,
            consumed: 0,
            window,
            closed: false,
            #[cfg(not(target_arch = "wasm32"))]
            pending: VecDeque::new(),
            #[cfg(any(feature = "server", feature = "python"))]
            http: None,
        }
    }

    /// Whether the receiver hands the data to the browser.
    fn is_browser(&self) -> bool {
        matches!(self.sink, Some(Sink::Browser))
    }
}

/// Changes to make once the lock is released.
#[derive(Default)]
struct Effects {
    events: Vec<EngineEvent>,
    downloads: Vec<BrowserDownload>,
    wake_pump: bool,
    wake_free: bool,
    #[cfg(not(target_arch = "wasm32"))]
    wake_sinks: bool,
}

/// An offer handed to the application.
#[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
pub(crate) struct RawOffer {
    pub(crate) token: OfferToken,
    pub(crate) body: OfferBody,
    pub(crate) meta: Bytes,
}

/// What [`Engine::client_reserve`] came to.
pub(crate) enum Reserve {
    /// The endpoint is busy; nothing changed.
    Busy,
    /// The send cannot start; the endpoint's view shows why.
    Failed,
    /// The endpoint is reserved for the send, with its encoded metadata.
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    Reserved(Arc<TransferShared>, Bytes),
}

/// The right to answer one offer. Dropping it unanswered rejects the offer.
pub(crate) struct OfferToken {
    engine: Engine,
    endpoint: u64,
    serial: u32,
    shared: Arc<TransferShared>,
    answered: bool,
    /// Set while a receiver runs: a drop then leaves the rejection to it.
    defer: Option<Arc<Mutex<Defer>>>,
}

/// Whether the drop of an unanswered token waits for its receiver.
struct Defer {
    /// The receiver still runs; a drop only records itself.
    armed: bool,
    /// The token was dropped unanswered while armed.
    dropped: bool,
}

/// The rejection of an offer whose token is dropped while its receiver runs;
/// [`Self::finish`] makes it, once the receiver has returned.
#[cfg_attr(not(feature = "server"), allow(dead_code))]
pub(crate) struct DeferredReject {
    marker: Arc<Mutex<Defer>>,
    /// Answers for the dropped token; it never rejects on its own drop.
    token: OfferToken,
}

/// The reason of an offer that was not answered.
pub(crate) const NOT_ANSWERED: &str = "the offer was not answered";

impl Engine {
    pub(crate) fn new(side: Side, repaint: Option<Repaint>) -> Self {
        Self(Arc::new_cyclic(|this| Inner {
            side,
            state: Mutex::new(State {
                connection: None,
                generation: 0,
                endpoints: HashMap::new(),
                queue: VecDeque::new(),
                next_key: 0,
                next_waiter: 0,
                limits: TransferLimits::default(),
            }),
            free: Condvar::new(),
            pump: Notify::new(),
            #[cfg(not(target_arch = "wasm32"))]
            sinks: Notify::new(),
            repaint,
            events: OnceLock::new(),
            tickets: OnceLock::new(),
            this: this.clone(),
        }))
    }

    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    pub(super) fn from_inner(inner: Arc<Inner>) -> Self {
        Self(inner)
    }

    /// Sets how browser downloads start; only the first call has an effect.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn set_ticket_hook(&self, hook: TicketHook) {
        let _ = self.0.tickets.set(hook);
    }

    /// Sets where events go; only the first call has an effect.
    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    pub(crate) fn set_event_hook(&self, hook: EventHook) {
        let _ = self.0.events.set(hook);
    }

    /// Adds an endpoint. A client takes the offers of its receiving
    /// endpoints itself; a server needs a receiver set first. Returns what
    /// a client endpoint shows.
    pub(crate) fn register(
        &self,
        endpoint: u64,
        role: Role,
        meta_type: u32,
    ) -> Option<Arc<EndpointView>> {
        // A client endpoint always takes its offers: they wait for the
        // application to read and answer them.
        let client = self.0.side == Side::Client;
        let has_receiver = client;
        let view = client.then(|| EndpointView::new(self.0.repaint.clone()));
        self.0.state.lock().endpoints.insert(
            endpoint,
            Endpoint {
                role,
                meta_type,
                has_receiver,
                next_serial: 0,
                current: None,
                reserved: None,
                last: None,
                view: view.clone(),
                waiters: VecDeque::new(),
                #[cfg(any(test, feature = "bench"))]
                discard: false,
            },
        );
        view
    }

    /// A new transfer of `endpoint`, shown by `view` on a client.
    fn new_shared(
        &self,
        view: Option<&Arc<EndpointView>>,
        endpoint: u64,
        key: u64,
    ) -> Arc<TransferShared> {
        TransferShared::new(
            self.0.this.clone(),
            endpoint,
            key,
            self.0.repaint.clone(),
            view,
        )
    }

    /// Accepts every offer of the receiving `endpoint` at once and drops its
    /// data, for benchmarks.
    #[cfg(any(test, feature = "bench"))]
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) fn discard_offers(&self, endpoint: u64) {
        if let Some(ep) = self.0.state.lock().endpoints.get_mut(&endpoint) {
            ep.has_receiver = true;
            ep.discard = true;
        }
    }

    /// Sets whether a receiver takes the offers of `endpoint`. Without one,
    /// an offer that is waiting is rejected.
    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    pub(crate) fn set_receiver(&self, endpoint: u64, present: bool) {
        let mut fx = Effects::default();
        {
            let mut state = self.0.state.lock();
            let Some(ep) = state.endpoints.get_mut(&endpoint) else {
                return;
            };
            ep.has_receiver = present;
            let waiting = ep
                .current
                .as_ref()
                .filter(|t| t.phase == Phase::Offered && !t.taken)
                .map(|t| t.serial);
            if !present && let Some(serial) = waiting {
                let kind = RejectKind::NoReceiver;
                self.reject_locked(&mut state, endpoint, serial, kind, "", None, &mut fx);
            }
        }
        self.apply(fx);
    }

    // Connection ---------------------------------------------------------

    /// Attaches a new connection; returns its generation for [`Self::pump`]
    /// and [`Self::detach`].
    /// The window and chunk of the transfers that start from now on.
    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    pub(crate) fn limits(&self) -> TransferLimits {
        self.0.state.lock().limits
    }

    /// Sets the window and chunk of the transfers that start from now on; a
    /// running transfer keeps its window. An offer this peer made and that
    /// is not accepted yet takes the new window.
    pub(crate) fn set_limits(&self, limits: TransferLimits) {
        self.0.state.lock().limits = limits;
    }

    pub(crate) fn attach(&self, lane: StateLane) -> u64 {
        let mut state = self.0.state.lock();
        state.generation += 1;
        let generation = state.generation;
        state.connection = Some(Connection { lane, generation });
        generation
    }

    /// Writes the chunks of sinks that block, for the connection of
    /// `generation`, until it is detached. Each batch runs on a blocking
    /// thread; credit goes back once it is written, so a slow disk slows the
    /// sender down.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn sink_worker(&self, generation: u64) {
        loop {
            let job = {
                let mut state = self.0.state.lock();
                if state
                    .connection
                    .as_ref()
                    .is_none_or(|c| c.generation != generation)
                {
                    return;
                }
                Self::next_sink_job(&mut state)
            };
            let Some((job, batch)) = job else {
                self.0.sinks.notified().await;
                continue;
            };
            let written = tokio::task::spawn_blocking(move || batch.write())
                .await
                .map_err(|error| error.to_string());
            if !self.sink_written(generation, job, written) {
                return;
            }
        }
    }

    /// Takes the outcome of a written batch: the sink goes back to its
    /// transfer and the bytes count as consumed, or the transfer fails.
    /// Returns whether the connection of `generation` is still attached.
    #[cfg(not(target_arch = "wasm32"))]
    fn sink_written(
        &self,
        generation: u64,
        job: SinkJob,
        written: Result<SinkWritten, String>,
    ) -> bool {
        let SinkJob {
            endpoint,
            serial,
            shared,
            single,
            len,
        } = job;
        let mut fx = Effects::default();
        {
            let mut state = self.0.state.lock();
            if state
                .connection
                .as_ref()
                .is_none_or(|c| c.generation != generation)
            {
                return false;
            }
            // The transfer the batch was taken from, unless it ended
            // meanwhile; another one with its serial is not it.
            let current = Self::current_mut(&mut state, endpoint, serial)
                .filter(|t| Arc::ptr_eq(&t.shared, &shared));
            match (written, current) {
                (Ok((sink, Ok(()))), Some(t)) => {
                    t.sink = Some(Sink::Files { sink, single });
                    self.consumed(&mut state, endpoint, serial, len, &mut fx);
                }
                (Ok((_, Err(error))), Some(_)) => {
                    let error = TransferError::Io(error.to_string());
                    self.fail_locked(&mut state, endpoint, serial, error, &mut fx);
                }
                (Err(error), Some(_)) => {
                    let error = TransferError::Io(format!("writing failed: {error}"));
                    self.fail_locked(&mut state, endpoint, serial, error, &mut fx);
                }
                // Dropping the sink removes the partial file.
                (_, None) => {}
            }
        }
        self.apply(fx);
        true
    }

    /// Takes the sink of a transfer that has chunks to write, with up to a
    /// batch of them.
    #[cfg(not(target_arch = "wasm32"))]
    fn next_sink_job(state: &mut State) -> Option<(SinkJob, SinkBatch)> {
        for (&endpoint, ep) in &mut state.endpoints {
            let Some(t) = ep
                .current
                .as_mut()
                .filter(|t| t.phase == Phase::Receiving && !t.pending.is_empty())
            else {
                continue;
            };
            let (sink, single) = match t.sink.take() {
                Some(Sink::Files { sink, single }) => (sink, single),
                other => {
                    t.sink = other;
                    continue;
                }
            };
            let mut chunks = Vec::new();
            let mut len = 0;
            while len < SINK_BATCH
                && let Some(data) = t.pending.pop_front()
            {
                len += data.len();
                chunks.push(data);
            }
            let len = len as u64;
            let job = SinkJob {
                endpoint,
                serial: t.serial,
                shared: t.shared.clone(),
                single,
                len,
            };
            let batch = SinkBatch {
                sink,
                chunks,
                finishing: t.consumed + len == t.total,
            };
            return Some((job, batch));
        }
        None
    }

    /// Detaches the connection of `generation`: every unfinished transfer
    /// fails as disconnected. Detaching an older generation does nothing.
    pub(crate) fn detach(&self, generation: u64) {
        let mut fx = Effects::default();
        {
            let mut state = self.0.state.lock();
            if state
                .connection
                .as_ref()
                .is_none_or(|c| c.generation != generation)
            {
                return;
            }
            state.connection = None;
            state.queue.clear();
            let ids: Vec<u64> = state.endpoints.keys().copied().collect();
            for id in ids {
                Self::unshow_offer(&state, id);
                Self::finish_locked(
                    &mut state,
                    id,
                    TransferStatus::Failed(TransferError::Disconnected),
                    &mut fx,
                );
                // A send whose files are still being picked ends too; the files
                // must not go to whatever connection comes next.
                if let Some(reserved) = state
                    .endpoints
                    .get_mut(&id)
                    .and_then(|ep| ep.reserved.take())
                {
                    reserved.set_status(TransferStatus::Failed(TransferError::Disconnected));
                }
            }
            fx.wake_free = true;
            fx.wake_pump = true;
            #[cfg(not(target_arch = "wasm32"))]
            {
                fx.wake_sinks = true;
            }
        }
        self.apply(fx);
    }

    /// Sends the data of accepted transfers into `data`, one chunk at a time
    /// and only within the receiver's credit, until the connection of
    /// `generation` is detached or `data` is closed.
    pub(crate) async fn pump(&self, generation: u64, data: mpsc::Sender<Vec<u8>>) {
        loop {
            let job = {
                let mut state = self.0.state.lock();
                if state
                    .connection
                    .as_ref()
                    .is_none_or(|c| c.generation != generation)
                {
                    return;
                }
                self.next_job(&mut state)
            };
            let Some((endpoint, serial, mut source, len)) = job else {
                self.0.pump.notified().await;
                continue;
            };

            let read = source.read(len).await;

            let mut fx = Effects::default();
            let frame = {
                let mut state = self.0.state.lock();
                if state
                    .connection
                    .as_ref()
                    .is_none_or(|c| c.generation != generation)
                {
                    return;
                }
                self.chunk_read(&mut state, endpoint, serial, source, len, read, &mut fx)
            };
            self.apply(fx);
            if let Some(frame) = frame
                && data.send(frame).await.is_err()
            {
                return;
            }
        }
    }

    /// Takes the source of the head transfer and the length of its next
    /// chunk, or `None` when nothing may be sent now.
    fn next_job(&self, state: &mut State) -> Option<(u64, u32, Source, usize)> {
        let chunk = state.limits.chunk as u64;
        while let Some(&(endpoint, serial)) = state.queue.front() {
            let transfer = state
                .endpoints
                .get_mut(&endpoint)
                .and_then(|ep| ep.current.as_mut())
                .filter(|t| t.serial == serial);
            let Some(transfer) = transfer else {
                state.queue.pop_front();
                continue;
            };
            // The next transfer starts only once the receiver confirmed this
            // one: its last window may still be in flight, and starting the
            // next would put a second window on the connection.
            if transfer.phase != Phase::Sending {
                return None;
            }
            // The pump holds the source while it reads; it takes one chunk at a time.
            transfer.source.as_ref()?;
            let remaining = transfer.total - transfer.sent;
            let len = remaining.min(transfer.credit).min(chunk);
            // An empty transfer still sends one empty last chunk.
            if len == 0 && remaining > 0 {
                return None;
            }
            transfer.credit -= len;
            transfer.shared.set_status(TransferStatus::Running);
            let source = transfer.source.take()?;
            return Some((endpoint, serial, source, len as usize));
        }
        None
    }

    /// Records a chunk the pump has read; returns the encoded chunk to send.
    #[allow(clippy::too_many_arguments)]
    fn chunk_read(
        &self,
        state: &mut State,
        endpoint: u64,
        serial: u32,
        source: Source,
        len: usize,
        read: Result<Vec<u8>, String>,
        fx: &mut Effects,
    ) -> Option<Vec<u8>> {
        // A transfer cancelled while its chunk was read is gone.
        Self::current_mut(state, endpoint, serial).filter(|t| t.phase == Phase::Sending)?;
        let chunk = match read {
            Ok(chunk) if chunk.len() == len => chunk,
            Ok(_) => {
                let error = TransferError::Io("the data changed size after the offer".to_string());
                self.fail_locked(state, endpoint, serial, error, fx);
                return None;
            }
            Err(error) => {
                self.fail_locked(state, endpoint, serial, TransferError::Io(error), fx);
                return None;
            }
        };
        let transfer = Self::current_mut(state, endpoint, serial).expect("checked above");
        transfer.source = Some(source);
        transfer.sent += len as u64;
        transfer.shared.set_done_bytes(transfer.sent);
        let last = transfer.sent == transfer.total;
        if last {
            // It leaves the queue once the receiver confirms it.
            transfer.phase = Phase::AwaitFinish;
            transfer.source = None;
        }
        fx.wake_pump = true;
        Some(self.encode(endpoint, &TransferFrame::Chunk { serial, last }, &chunk))
    }

    // Frames from the other peer ----------------------------------------------

    /// Handles a transfer frame from the connection's reader. It never waits:
    /// sinks that block are written by their own worker.
    pub(crate) fn handle_frame(&self, endpoint: u64, frame: TransferFrame, payload: Bytes) {
        let mut fx = Effects::default();
        {
            let mut state = self.0.state.lock();
            let Some(role) = state.endpoints.get(&endpoint).map(|ep| ep.role) else {
                if let TransferFrame::Offer { serial, .. } = frame {
                    self.emit(
                        &state,
                        endpoint,
                        &TransferFrame::Reject {
                            serial,
                            kind: RejectKind::Rejected,
                        },
                        b"unknown endpoint",
                    );
                }
                return;
            };
            match (role, frame) {
                (Role::Receive, TransferFrame::Offer { serial, meta_type }) => {
                    self.on_offer(&mut state, endpoint, serial, meta_type, &payload, &mut fx);
                }
                (Role::Receive, TransferFrame::Chunk { serial, last }) => {
                    self.on_chunk(&mut state, endpoint, serial, last, &payload, &mut fx);
                }
                (Role::Send, TransferFrame::Accept { serial, mode }) => {
                    self.on_accept(&mut state, endpoint, serial, mode, &mut fx);
                }
                (Role::Send, TransferFrame::Reject { serial, kind }) => {
                    if self.current(&state, endpoint, serial, &[Phase::Offered]) {
                        let reason = String::from_utf8_lossy(&payload).into_owned();
                        Self::finish_locked(
                            &mut state,
                            endpoint,
                            TransferStatus::Failed(rejection(kind, reason)),
                            &mut fx,
                        );
                    }
                }
                (Role::Send, TransferFrame::Credit { serial, bytes }) => {
                    if let Some(t) = Self::current_mut(&mut state, endpoint, serial)
                        && t.phase == Phase::Sending
                    {
                        t.credit += u64::from(bytes);
                        fx.wake_pump = true;
                    }
                }
                (Role::Send, TransferFrame::Finished { serial, error }) => {
                    if self.current(&state, endpoint, serial, &[]) {
                        let status = match error {
                            None if self.current(
                                &state,
                                endpoint,
                                serial,
                                &[Phase::AwaitFinish],
                            ) =>
                            {
                                TransferStatus::Done
                            }
                            None => TransferStatus::Failed(TransferError::Protocol(
                                "the receiver finished before all data was sent".to_string(),
                            )),
                            Some(code) => TransferStatus::Failed(TransferError::from_wire(
                                code,
                                String::from_utf8_lossy(&payload).into_owned(),
                            )),
                        };
                        Self::finish_locked(&mut state, endpoint, status, &mut fx);
                    }
                }
                (
                    Role::Receive,
                    TransferFrame::Finished {
                        serial,
                        error: None,
                    },
                ) if Self::current_mut(&mut state, endpoint, serial)
                    .is_some_and(|t| t.phase == Phase::Receiving && t.is_browser()) =>
                {
                    // The server sent every browser download.
                    Self::finish_locked(&mut state, endpoint, TransferStatus::Done, &mut fx);
                }
                (Role::Receive, TransferFrame::Finished { serial, error }) => {
                    if self.current(&state, endpoint, serial, &[]) {
                        let error = match error {
                            Some(code) => TransferError::from_wire(
                                code,
                                String::from_utf8_lossy(&payload).into_owned(),
                            ),
                            None => TransferError::Protocol(
                                "the sender confirmed its own transfer".to_string(),
                            ),
                        };
                        Self::finish_locked(
                            &mut state,
                            endpoint,
                            TransferStatus::Failed(error),
                            &mut fx,
                        );
                    }
                }
                (_, TransferFrame::Cancel { serial }) => {
                    if self.current(&state, endpoint, serial, &[]) {
                        // An offer withdrawn before it was answered leaves
                        // nothing to show.
                        Self::unshow_offer(&state, endpoint);
                        let reason = (!payload.is_empty())
                            .then(|| String::from_utf8_lossy(&payload).into_owned());
                        Self::finish_locked(
                            &mut state,
                            endpoint,
                            TransferStatus::Failed(TransferError::Cancelled {
                                by_peer: true,
                                reason,
                            }),
                            &mut fx,
                        );
                    }
                }
                (
                    Role::Receive,
                    TransferFrame::Ticket {
                        serial,
                        file,
                        ticket,
                    },
                ) => {
                    if let Some(t) = Self::current_mut(&mut state, endpoint, serial)
                        .filter(|t| t.phase == Phase::Receiving && t.is_browser())
                    {
                        let name = match t.body.files.get(file as usize) {
                            Some(entry) => names::flatten(&entry.name),
                            None => zip_name(&t.body.name),
                        };
                        let ticket = ticket.iter().map(|b| format!("{b:02x}")).collect();
                        fx.downloads.push(BrowserDownload { ticket, name });
                    }
                }
                (
                    Role::Receive,
                    TransferFrame::HttpProgress {
                        serial,
                        done,
                        files_done: _,
                    },
                ) => {
                    if let Some(t) = Self::current_mut(&mut state, endpoint, serial)
                        .filter(|t| t.phase == Phase::Receiving && t.is_browser())
                    {
                        t.shared.set_done_bytes(done.min(t.total));
                        t.shared.set_status(TransferStatus::Running);
                    }
                }
                // A frame the endpoint's role does not use.
                (_, frame) => {
                    let serial = frame.serial();
                    if self.current(&state, endpoint, serial, &[]) {
                        self.fail_locked(
                            &mut state,
                            endpoint,
                            serial,
                            TransferError::Protocol(format!("unexpected frame {frame:?}")),
                            &mut fx,
                        );
                    }
                }
            }
        }
        self.apply(fx);
    }

    fn on_offer(
        &self,
        state: &mut State,
        endpoint: u64,
        serial: u32,
        meta_type: u32,
        payload: &[u8],
        fx: &mut Effects,
    ) {
        let reject_as = |state: &State, kind: RejectKind, reason: &str| {
            self.emit(
                state,
                endpoint,
                &TransferFrame::Reject { serial, kind },
                reason.as_bytes(),
            );
        };
        let reject = |state: &State, reason: &str| reject_as(state, RejectKind::Rejected, reason);
        // The same limits a local send checks, so a peer cannot make this
        // endpoint hold more. A payload over both limits together is not even
        // decoded.
        const TOO_LARGE: &str = "the offer is too large";
        if payload.len() > 2 * VALUE_MAX_SIZE {
            return reject(state, TOO_LARGE);
        }
        let (body, meta) = match decode_offer(payload) {
            Ok(decoded) => decoded,
            Err(error) => return reject(state, &error),
        };
        if meta.len() > VALUE_MAX_SIZE || payload.len() - meta.len() > VALUE_MAX_SIZE {
            return reject(state, TOO_LARGE);
        }
        if let Err(error) = names::validate_offer(&body) {
            return reject(state, &format!("invalid offer: {error}"));
        }
        let key = state.next_key;
        let window = state.limits.window;
        let ep = state.endpoints.get_mut(&endpoint).expect("endpoint exists");
        if ep.meta_type != meta_type {
            return reject(state, "the metadata type does not match");
        }
        if ep.current.is_some() {
            return reject(state, "the endpoint already has an unfinished transfer");
        }
        if !ep.has_receiver {
            return reject_as(state, RejectKind::NoReceiver, "");
        }
        let shared = self.new_shared(ep.view.as_ref(), endpoint, key);
        let meta = Bytes::copy_from_slice(meta);
        shared.bind(
            &body.name,
            body.files.iter().map(|f| f.size).collect(),
            meta.clone(),
        );
        #[cfg(any(test, feature = "bench"))]
        if ep.discard {
            let mut transfer = Transfer::new(serial, shared, body, meta, window);
            transfer.phase = Phase::Receiving;
            transfer.sink = Some(Sink::Discard);
            ep.current = Some(transfer);
            state.next_key += 1;
            let mode = AcceptMode::Lane;
            self.emit(
                state,
                endpoint,
                &TransferFrame::Accept { serial, mode },
                &[],
            );
            return;
        }
        if let Some(view) = &ep.view {
            view.show_offer(&shared);
        }
        ep.current = Some(Transfer::new(serial, shared, body, meta, window));
        state.next_key += 1;
        fx.events.push(EngineEvent::Offer { endpoint });
        if let Some(repaint) = &self.0.repaint {
            repaint(None);
        }
    }

    fn on_chunk(
        &self,
        state: &mut State,
        endpoint: u64,
        serial: u32,
        last: bool,
        payload: &Bytes,
        fx: &mut Effects,
    ) {
        let Some(t) = Self::current_mut(state, endpoint, serial) else {
            // A late chunk of a cancelled transfer.
            return;
        };
        if t.phase != Phase::Receiving {
            let error = TransferError::Protocol("data arrived before the accept".to_string());
            self.fail_locked(state, endpoint, serial, error, fx);
            return;
        }
        let len = payload.len() as u64;
        // A sender never sends an empty chunk, except as the whole of an empty
        // transfer; one that carries nothing would cost the peer no credit.
        let error = if t.closed {
            Some("data after the last chunk")
        } else if len == 0 && t.total > 0 {
            Some("an empty chunk")
        } else if t.received + len > t.total {
            Some("more data than announced")
        } else if t.received + len > t.granted() {
            Some("data beyond the granted credit")
        } else if last != (t.received + len == t.total) {
            Some("the last chunk does not end the data")
        } else {
            None
        };
        if let Some(error) = error {
            let error = TransferError::Protocol(error.to_string());
            self.fail_locked(state, endpoint, serial, error, fx);
            return;
        }
        t.received += len;
        t.closed = last;
        t.shared.set_status(TransferStatus::Running);
        // Without a sink here, the sink worker holds it.
        if t.sink.as_ref().is_some_and(Sink::is_inline) {
            let sink = t.sink.as_mut().expect("checked above");
            if let Err(error) = sink.write_inline(payload) {
                self.fail_locked(state, endpoint, serial, error, fx);
                return;
            }
            self.consumed(state, endpoint, serial, len, fx);
            return;
        }
        // The sink worker writes it, in order.
        #[cfg(not(target_arch = "wasm32"))]
        {
            t.pending.push_back(payload.clone());
            fx.wake_sinks = true;
        }
    }

    /// Records that the sink took `len` more bytes: returns credit and, once
    /// everything is in, completes the transfer.
    fn consumed(&self, state: &mut State, endpoint: u64, serial: u32, len: u64, fx: &mut Effects) {
        let Some(t) = Self::current_mut(state, endpoint, serial) else {
            return;
        };
        let granted = t.granted();
        t.consumed += len;
        t.shared.set_done_bytes(t.consumed);
        if t.consumed == t.total {
            if let Some(data) = t.sink.take().and_then(Sink::into_data) {
                t.shared.set_data(data);
            }
            self.emit(
                state,
                endpoint,
                &TransferFrame::Finished {
                    serial,
                    error: None,
                },
                &[],
            );
            Self::finish_locked(state, endpoint, TransferStatus::Done, fx);
            return;
        }
        // What the sink took goes back as credit, so the sender keeps a
        // steady window in flight instead of refilling it in bursts.
        let bytes = (t.granted() - granted) as u32;
        if bytes > 0 {
            self.emit(
                state,
                endpoint,
                &TransferFrame::Credit { serial, bytes },
                &[],
            );
        }
    }

    fn on_accept(
        &self,
        state: &mut State,
        endpoint: u64,
        serial: u32,
        mode: AcceptMode,
        fx: &mut Effects,
    ) {
        if !self.current(state, endpoint, serial, &[Phase::Offered]) {
            return;
        }
        if mode != AcceptMode::Lane {
            // Only a server has the port a browser fetches from, whatever
            // this build can do.
            #[cfg(any(feature = "server", feature = "python"))]
            if self.0.side == Side::Server {
                self.start_http(state, endpoint, serial, mode == AcceptMode::HttpBundled, fx);
                return;
            }
            let error = TransferError::Unsupported("browser downloads need a server".into());
            self.fail_locked(state, endpoint, serial, error, fx);
            return;
        }
        // The window of now, not of the offer: a client may offer before the
        // server's limits reach it, but the accept always comes after them.
        let window = state.limits.window;
        let t = Self::current_mut(state, endpoint, serial).expect("checked above");
        t.phase = Phase::Sending;
        t.credit = t.total.min(window);
        state.queue.push_back((endpoint, serial));
        fx.wake_pump = true;
    }

    // Sending ------------------------------------------------------------------

    /// Offers `body` on a sending endpoint; the data comes from `source`.
    ///
    /// Fails without effect when no connection is attached, when the endpoint
    /// is busy, or when the offer is invalid.
    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    pub(crate) fn send(
        &self,
        endpoint: u64,
        body: OfferBody,
        meta: Bytes,
        source: Source,
    ) -> Result<Arc<TransferShared>, TransferError> {
        let payload = Self::offer_payload(&body, &meta)?;
        let mut state = self.0.state.lock();
        let ep = Self::sending_endpoint(&mut state, endpoint)?;
        if ep.is_busy() || !ep.waiters.is_empty() {
            return Err(TransferError::Busy);
        }
        Ok(self.offer_locked(&mut state, endpoint, None, body, meta, source, &payload))
    }

    /// Like [`Self::send`], but waits for the endpoint to become free, up to
    /// `timeout`. Threads that wait are served in the order they called.
    #[cfg(any(feature = "server", feature = "python"))]
    pub(crate) fn send_wait(
        &self,
        endpoint: u64,
        body: OfferBody,
        meta: Bytes,
        source: Source,
        timeout: Option<Duration>,
    ) -> Result<Arc<TransferShared>, TransferError> {
        let payload = Self::offer_payload(&body, &meta)?;
        let deadline = timeout.map(|timeout| std::time::Instant::now() + timeout);
        let mut state = self.0.state.lock();
        Self::sending_endpoint(&mut state, endpoint)?;
        // The send belongs to the connection it was called on: after a
        // reconnect it fails, also when the new client is already there.
        let generation = state.connection.as_ref().map(|c| c.generation);
        let connected = |state: &State| {
            generation.is_some() && state.connection.as_ref().map(|c| c.generation) == generation
        };
        let ticket = state.next_waiter;
        state.next_waiter += 1;
        let leave = |state: &mut State| {
            if let Some(ep) = state.endpoints.get_mut(&endpoint) {
                ep.waiters.retain(|waiter| *waiter != ticket);
            }
        };
        state
            .endpoints
            .get_mut(&endpoint)
            .expect("checked above")
            .waiters
            .push_back(ticket);
        loop {
            if !connected(&state) {
                leave(&mut state);
                drop(state);
                self.0.free.notify_all();
                return Err(TransferError::NotConnected);
            }
            let ep = state.endpoints.get(&endpoint).expect("checked above");
            if !ep.is_busy() && ep.waiters.front() == Some(&ticket) {
                break;
            }
            let timed_out = match deadline {
                Some(deadline) => self.0.free.wait_until(&mut state, deadline).timed_out(),
                None => {
                    self.0.free.wait(&mut state);
                    false
                }
            };
            if timed_out {
                let ep = state.endpoints.get(&endpoint).expect("checked above");
                if !(connected(&state) && !ep.is_busy() && ep.waiters.front() == Some(&ticket)) {
                    leave(&mut state);
                    drop(state);
                    self.0.free.notify_all();
                    return Err(TransferError::Timeout);
                }
            }
        }
        leave(&mut state);
        let shared = self.offer_locked(&mut state, endpoint, None, body, meta, source, &payload);
        drop(state);
        self.0.free.notify_all();
        Ok(shared)
    }

    /// Offers the files picked for a reserved send. A failure ends the
    /// handle.
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) fn send_reserved(
        &self,
        shared: &Arc<TransferShared>,
        body: OfferBody,
        meta: Bytes,
        source: Source,
    ) {
        let endpoint = shared.endpoint;
        let payload = match Self::offer_payload(&body, &meta) {
            Ok(payload) => payload,
            Err(error) => return self.release(shared, error),
        };
        let mut state = self.0.state.lock();
        let reserved = state
            .endpoints
            .get(&endpoint)
            .and_then(|ep| ep.reserved.as_ref())
            .is_some_and(|reserved| Arc::ptr_eq(reserved, shared));
        if !reserved {
            // Cancelled, or ended by a disconnect, while the files were
            // picked. A reservation never outlives its connection.
            return;
        }
        state
            .endpoints
            .get_mut(&endpoint)
            .expect("reserved")
            .reserved = None;
        self.offer_locked(
            &mut state,
            endpoint,
            Some(shared.clone()),
            body,
            meta,
            source,
            &payload,
        );
    }

    /// Ends a reserved send without an offer.
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) fn release(&self, shared: &Arc<TransferShared>, error: TransferError) {
        {
            let mut state = self.0.state.lock();
            if let Some(ep) = state.endpoints.get_mut(&shared.endpoint)
                && ep
                    .reserved
                    .as_ref()
                    .is_some_and(|reserved| Arc::ptr_eq(reserved, shared))
            {
                ep.reserved = None;
            }
            // Under the lock, so a cancel never finds the endpoint free while
            // its view still shows the send pending.
            shared.set_status(TransferStatus::Failed(error));
        }
        self.0.free.notify_all();
    }

    fn check_meta(meta: &[u8]) -> Result<(), TransferError> {
        if meta.len() > VALUE_MAX_SIZE {
            return Err(TransferError::Meta(format!(
                "{} bytes, at most {VALUE_MAX_SIZE}",
                meta.len()
            )));
        }
        Ok(())
    }

    fn offer_payload(body: &OfferBody, meta: &[u8]) -> Result<Vec<u8>, TransferError> {
        names::validate_offer(body).map_err(TransferError::InvalidInput)?;
        Self::check_meta(meta)?;
        let body_len = postcard::experimental::serialized_size(body)
            .map_err(|e| TransferError::InvalidInput(e.to_string()))?;
        if body_len > VALUE_MAX_SIZE {
            return Err(TransferError::InvalidInput(
                "too many files for one transfer".to_string(),
            ));
        }
        encode_offer(body, meta).map_err(TransferError::InvalidInput)
    }

    fn sending_endpoint(state: &mut State, endpoint: u64) -> Result<&mut Endpoint, TransferError> {
        if state.connection.is_none() {
            return Err(TransferError::NotConnected);
        }
        match state.endpoints.get_mut(&endpoint) {
            Some(ep) if ep.role == Role::Send => Ok(ep),
            _ => Err(TransferError::InvalidInput(
                "the endpoint does not send".to_string(),
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn offer_locked(
        &self,
        state: &mut State,
        endpoint: u64,
        shared: Option<Arc<TransferShared>>,
        body: OfferBody,
        meta: Bytes,
        source: Source,
        payload: &[u8],
    ) -> Arc<TransferShared> {
        let shared = shared.unwrap_or_else(|| {
            let key = state.next_key;
            state.next_key += 1;
            let view = state
                .endpoints
                .get(&endpoint)
                .and_then(|ep| ep.view.as_ref());
            self.new_shared(view, endpoint, key)
        });
        shared.bind(
            &body.name,
            body.files.iter().map(|f| f.size).collect(),
            meta.clone(),
        );
        let ep = state
            .endpoints
            .get_mut(&endpoint)
            .expect("checked by caller");
        let serial = ep.next_serial;
        ep.next_serial = ep.next_serial.wrapping_add(1);
        let meta_type = ep.meta_type;
        let mut transfer = Transfer::new(serial, shared.clone(), body, meta, state.limits.window);
        transfer.source = Some(source);
        transfer.exposed = true;
        ep.current = Some(transfer);
        ep.last = Some(shared.clone());
        self.emit(
            state,
            endpoint,
            &TransferFrame::Offer { serial, meta_type },
            payload,
        );
        shared
    }

    // Client endpoints ---------------------------------------------------------

    /// Offers `body` on a client's sending endpoint, as one send of the
    /// application; the endpoint's view shows how it goes.
    ///
    /// Returns `false` without effect while the endpoint is busy. Otherwise
    /// the view shows the send: pending, or failed for no connection, a
    /// metadata error or an invalid offer.
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) fn client_send(
        &self,
        endpoint: u64,
        body: OfferBody,
        meta: Result<Bytes, TransferError>,
        source: Source,
    ) -> bool {
        let payload = meta
            .clone()
            .and_then(|meta| Self::offer_payload(&body, &meta));
        let mut state = self.0.state.lock();
        let Some(ep) = state.endpoints.get(&endpoint) else {
            return false;
        };
        if ep.is_busy() || !ep.waiters.is_empty() {
            return false;
        }
        let view = ep.view.clone().expect("a client endpoint has a view");
        let checked = match Self::sending_endpoint(&mut state, endpoint) {
            Ok(_) => meta.and_then(|meta| payload.map(|payload| (meta, payload))),
            Err(error) => Err(error),
        };
        match checked {
            Ok((meta, payload)) => {
                let shared =
                    self.offer_locked(&mut state, endpoint, None, body, meta, source, &payload);
                view.show(&shared, view::PENDING);
            }
            Err(error) => view.fail_now(error),
        }
        true
    }

    /// Makes a client's sending endpoint busy while the files of a send are
    /// picked; the view shows the send as pending until
    /// [`Self::send_reserved`], [`Self::release`] or [`Self::release_idle`].
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) fn client_reserve(
        &self,
        endpoint: u64,
        meta: Result<Bytes, TransferError>,
    ) -> Reserve {
        let mut state = self.0.state.lock();
        let key = state.next_key;
        let Some(ep) = state.endpoints.get(&endpoint) else {
            return Reserve::Busy;
        };
        if ep.is_busy() || !ep.waiters.is_empty() {
            return Reserve::Busy;
        }
        let view = ep.view.clone().expect("a client endpoint has a view");
        let meta = Self::sending_endpoint(&mut state, endpoint)
            .and(meta)
            .and_then(|meta| Self::check_meta(&meta).map(|()| meta));
        let meta = match meta {
            Ok(meta) => meta,
            Err(error) => {
                view.fail_now(error);
                return Reserve::Failed;
            }
        };
        let shared = self.new_shared(Some(&view), endpoint, key);
        let ep = state.endpoints.get_mut(&endpoint).expect("checked above");
        ep.reserved = Some(shared.clone());
        state.next_key += 1;
        view.show(&shared, view::PENDING);
        Reserve::Reserved(shared, meta)
    }

    /// Ends a reserved send whose picker found nothing: the endpoint is
    /// free, and its view goes back to `Idle`. A reservation that already
    /// ended keeps what it showed.
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) fn release_idle(&self, shared: &Arc<TransferShared>) {
        {
            let mut state = self.0.state.lock();
            let Some(ep) = state.endpoints.get_mut(&shared.endpoint) else {
                return;
            };
            if !ep
                .reserved
                .as_ref()
                .is_some_and(|reserved| Arc::ptr_eq(reserved, shared))
            {
                return;
            }
            ep.reserved = None;
            if let Some(view) = &ep.view {
                view.unshow(shared);
            }
            shared.set_status(cancelled(None));
        }
        self.0.free.notify_all();
    }

    /// Stops what a client endpoint does and frees it at once; its view goes
    /// back to `Idle`. A reservation is dropped. A transfer in any phase is
    /// cancelled, and the other side hears of it.
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) fn cancel_endpoint(&self, endpoint: u64) {
        let mut fx = Effects::default();
        {
            let mut state = self.0.state.lock();
            let Some(ep) = state.endpoints.get_mut(&endpoint) else {
                return;
            };
            let view = ep.view.clone();
            if let Some(reserved) = ep.reserved.take() {
                if let Some(view) = &view {
                    view.unshow(&reserved);
                }
                reserved.set_status(cancelled(None));
                fx.wake_free = true;
            } else if let Some((serial, shared)) =
                ep.current.as_ref().map(|t| (t.serial, t.shared.clone()))
            {
                self.emit(&state, endpoint, &TransferFrame::Cancel { serial }, &[]);
                if let Some(view) = &view {
                    view.unshow(&shared);
                }
                Self::finish_locked(&mut state, endpoint, cancelled(None), &mut fx);
            }
        }
        self.apply(fx);
    }

    // Receiving ----------------------------------------------------------------

    /// Hands the waiting offer of `endpoint` to the application, once.
    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    pub(crate) fn take_offer(&self, endpoint: u64) -> Option<RawOffer> {
        let mut state = self.0.state.lock();
        let t = state
            .endpoints
            .get_mut(&endpoint)?
            .current
            .as_mut()
            .filter(|t| t.phase == Phase::Offered && !t.taken)?;
        t.taken = true;
        Some(RawOffer {
            token: OfferToken {
                engine: self.clone(),
                endpoint,
                serial: t.serial,
                shared: t.shared.clone(),
                answered: false,
                defer: None,
            },
            body: t.body.clone(),
            meta: t.meta.clone(),
        })
    }

    /// The files and metadata of the offer of `key` that waits on
    /// `endpoint`, unanswered.
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) fn offer_for(&self, endpoint: u64, key: u64) -> Option<(OfferBody, Bytes)> {
        let state = self.0.state.lock();
        let t = state
            .endpoints
            .get(&endpoint)?
            .current
            .as_ref()
            .filter(|t| t.phase == Phase::Offered && !t.taken && t.shared.key == key)?;
        Some((t.body.clone(), t.meta.clone()))
    }

    /// The right to answer the offer of `key`, once, while it waits on
    /// `endpoint` unanswered. Keys are never used again, so an offer that
    /// was withdrawn, replaced or answered never matches.
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    pub(crate) fn answer_token(&self, endpoint: u64, key: u64) -> Option<OfferToken> {
        let mut state = self.0.state.lock();
        let t = state
            .endpoints
            .get_mut(&endpoint)?
            .current
            .as_mut()
            .filter(|t| t.phase == Phase::Offered && !t.taken && t.shared.key == key)?;
        t.taken = true;
        Some(OfferToken {
            engine: self.clone(),
            endpoint,
            serial: t.serial,
            shared: t.shared.clone(),
            answered: false,
            defer: None,
        })
    }

    /// The most recent transfer of `endpoint` the application has a handle
    /// for.
    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    pub(crate) fn last(&self, endpoint: u64) -> Option<Arc<TransferShared>> {
        self.0.state.lock().endpoints.get(&endpoint)?.last.clone()
    }

    /// Whether `endpoint` has an unfinished transfer or a send being picked.
    #[cfg(test)]
    pub(crate) fn is_busy(&self, endpoint: u64) -> bool {
        self.0
            .state
            .lock()
            .endpoints
            .get(&endpoint)
            .is_some_and(Endpoint::is_busy)
    }

    /// Cancels the transfer of `shared`.
    #[cfg_attr(not(any(feature = "server", feature = "python")), allow(dead_code))]
    pub(crate) fn cancel(&self, shared: &Arc<TransferShared>, reason: Option<String>) {
        let mut fx = Effects::default();
        {
            let mut state = self.0.state.lock();
            let endpoint = shared.endpoint;
            let Some(ep) = state.endpoints.get_mut(&endpoint) else {
                drop(state);
                shared.set_status(cancelled(reason));
                return;
            };
            if ep.reserved.as_ref().is_some_and(|r| Arc::ptr_eq(r, shared)) {
                ep.reserved = None;
                shared.set_status(cancelled(reason));
                fx.wake_free = true;
            } else if let Some(serial) = ep
                .current
                .as_ref()
                .filter(|t| Arc::ptr_eq(&t.shared, shared))
                .map(|t| t.serial)
            {
                let payload = reason.clone().unwrap_or_default();
                self.emit(
                    &state,
                    endpoint,
                    &TransferFrame::Cancel { serial },
                    payload.as_bytes(),
                );
                Self::finish_locked(&mut state, endpoint, cancelled(reason), &mut fx);
            }
        }
        self.apply(fx);
    }

    // Helpers -------------------------------------------------------------------

    fn current(&self, state: &State, endpoint: u64, serial: u32, phases: &[Phase]) -> bool {
        state
            .endpoints
            .get(&endpoint)
            .and_then(|ep| ep.current.as_ref())
            .is_some_and(|t| t.serial == serial && (phases.is_empty() || phases.contains(&t.phase)))
    }

    fn current_mut(state: &mut State, endpoint: u64, serial: u32) -> Option<&mut Transfer> {
        state
            .endpoints
            .get_mut(&endpoint)?
            .current
            .as_mut()
            .filter(|t| t.serial == serial)
    }

    /// Returns a client's receiving endpoint to `Idle` when its current
    /// transfer is an offer not answered yet, also while its destination is
    /// being picked: an offer that ends unanswered leaves nothing to show.
    fn unshow_offer(state: &State, endpoint: u64) {
        let Some(ep) = state.endpoints.get(&endpoint) else {
            return;
        };
        if ep.role != Role::Receive {
            return;
        }
        if let (Some(view), Some(t)) = (&ep.view, &ep.current)
            && t.phase == Phase::Offered
        {
            view.unshow(&t.shared);
        }
    }

    /// Ends the current transfer of `endpoint` with `status`.
    fn finish_locked(
        state: &mut State,
        endpoint: u64,
        status: TransferStatus,
        fx: &mut Effects,
    ) -> Option<Transfer> {
        let ep = state.endpoints.get_mut(&endpoint)?;
        let transfer = ep.current.take()?;
        transfer.shared.set_status(status);
        if transfer.exposed {
            fx.events.push(EngineEvent::Finished {
                endpoint,
                handle: transfer.shared.clone(),
            });
        }
        let serial = transfer.serial;
        state.queue.retain(|entry| *entry != (endpoint, serial));
        fx.wake_free = true;
        fx.wake_pump = true;
        Some(transfer)
    }

    /// Fails the current transfer and tells the other side why.
    fn fail_locked(
        &self,
        state: &mut State,
        endpoint: u64,
        serial: u32,
        error: TransferError,
        fx: &mut Effects,
    ) {
        let (code, message) = error.wire();
        self.emit(
            state,
            endpoint,
            &TransferFrame::Finished {
                serial,
                error: Some(code as u8),
            },
            message.as_bytes(),
        );
        Self::finish_locked(state, endpoint, TransferStatus::Failed(error), fx);
    }

    /// Rejects an offer as `kind`; the local handle, if any, ends with
    /// `local`, or with the error the other side sees. The failure of a
    /// receiver is cut to [`crate::protocol::MAX_FAILURE_MESSAGE`] bytes, as
    /// the failure of a request is: an exception text or a panic message may
    /// be of any length.
    #[allow(clippy::too_many_arguments)]
    fn reject_locked(
        &self,
        state: &mut State,
        endpoint: u64,
        serial: u32,
        kind: RejectKind,
        reason: &str,
        local: Option<TransferError>,
        fx: &mut Effects,
    ) {
        let reason = match kind {
            RejectKind::Receiver => cut_failure_message(reason),
            RejectKind::Rejected | RejectKind::NoReceiver => Cow::Borrowed(reason),
        };
        let reason = reason.as_ref();
        self.emit(
            state,
            endpoint,
            &TransferFrame::Reject { serial, kind },
            reason.as_bytes(),
        );
        let error = local.unwrap_or_else(|| rejection(kind, reason.to_string()));
        Self::finish_locked(state, endpoint, TransferStatus::Failed(error), fx);
    }

    fn encode(&self, endpoint: u64, frame: &TransferFrame, payload: &[u8]) -> Vec<u8> {
        match self.0.side {
            Side::Server => encode_server(endpoint, frame, payload),
            Side::Client => encode_client(endpoint, frame, payload),
        }
    }

    /// Sends a control frame into the state lane, if a connection is attached.
    fn emit(&self, state: &State, endpoint: u64, frame: &TransferFrame, payload: &[u8]) {
        if let Some(connection) = &state.connection {
            (connection.lane)(self.encode(endpoint, frame, payload));
        }
    }

    fn apply(&self, fx: Effects) {
        if let Some(hook) = self.0.tickets.get() {
            for download in fx.downloads {
                hook(download);
            }
        }
        if fx.wake_pump {
            self.0.pump.notify_one();
        }
        if fx.wake_free {
            self.0.free.notify_all();
        }
        #[cfg(not(target_arch = "wasm32"))]
        if fx.wake_sinks {
            self.0.sinks.notify_one();
        }
        if !fx.events.is_empty()
            && let Some(hook) = self.0.events.get()
        {
            for event in fx.events {
                hook(event);
            }
        }
    }
}

/// The name of the zip a set of files is bundled into.
fn zip_name(set: &str) -> String {
    let flat = names::flatten(set);
    if flat.to_ascii_lowercase().ends_with(".zip") {
        flat
    } else {
        format!("{flat}.zip")
    }
}

/// The error of an offer the receiver rejected as `kind`.
fn rejection(kind: RejectKind, reason: String) -> TransferError {
    match kind {
        RejectKind::Rejected => TransferError::Rejected(reason),
        RejectKind::NoReceiver => TransferError::NoReceiver,
        RejectKind::Receiver => TransferError::Receiver(reason),
    }
}

fn cancelled(reason: Option<String>) -> TransferStatus {
    TransferStatus::Failed(TransferError::Cancelled {
        by_peer: false,
        reason,
    })
}

impl OfferToken {
    /// Holds back the rejection on drop until the returned
    /// [`DeferredReject`] is finished: a receiver that drops the token, or
    /// fails, decides how the offer is rejected once it has returned. A
    /// token still alive then is left alone.
    #[cfg_attr(not(feature = "server"), allow(dead_code))]
    pub(crate) fn defer_drop(&mut self) -> DeferredReject {
        let marker = Arc::new(Mutex::new(Defer {
            armed: true,
            dropped: false,
        }));
        self.defer = Some(marker.clone());
        DeferredReject {
            marker,
            token: OfferToken {
                engine: self.engine.clone(),
                endpoint: self.endpoint,
                serial: self.serial,
                shared: self.shared.clone(),
                answered: true,
                defer: None,
            },
        }
    }

    /// The transfer the offer becomes.
    #[cfg_attr(any(not(feature = "client"), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn shared(&self) -> &Arc<TransferShared> {
        &self.shared
    }

    /// Whether the endpoint still holds this offer, unanswered. A serial is
    /// reused by the next connection, so the transfer itself is compared.
    fn is_open(&self, state: &State) -> bool {
        state.connection.is_some()
            && state
                .endpoints
                .get(&self.endpoint)
                .and_then(|ep| ep.current.as_ref())
                .is_some_and(|t| {
                    t.serial == self.serial
                        && t.phase == Phase::Offered
                        && Arc::ptr_eq(&t.shared, &self.shared)
                })
    }

    /// Makes the transfer the application's: the endpoint's last one, and
    /// reported when it finishes.
    fn mark_exposed(&self) {
        let mut state = self.engine.0.state.lock();
        let Some(ep) = state.endpoints.get_mut(&self.endpoint) else {
            return;
        };
        if let Some(t) = ep
            .current
            .as_mut()
            .filter(|t| Arc::ptr_eq(&t.shared, &self.shared))
        {
            t.exposed = true;
        }
        ep.show(&self.shared);
    }

    /// Accepts the offer into `sink`. An offer the sink cannot take is
    /// rejected and the handle fails; an offer that was cancelled meanwhile
    /// returns its failed handle.
    #[cfg_attr(not(any(feature = "client", feature = "python")), allow(dead_code))]
    pub(crate) fn accept(
        self,
        sink: Sink,
        mode: AcceptMode,
        path: Option<PathBuf>,
    ) -> Arc<TransferShared> {
        let shared = self.shared.clone();
        self.accept_inner(sink, mode, path, true).unwrap_or(shared)
    }

    /// Accepts the offer into `sink`, like [`Self::accept`], but an offer
    /// the sink cannot take is rejected without a handle: the application
    /// gets the error, and no transfer of the endpoint to see or to hear of.
    #[cfg_attr(not(feature = "server"), allow(dead_code))]
    pub(crate) fn try_accept(
        self,
        sink: Sink,
        mode: AcceptMode,
        path: Option<PathBuf>,
    ) -> Result<Arc<TransferShared>, TransferError> {
        self.accept_inner(sink, mode, path, false)
    }

    /// Accepts the offer; `refused_handle` tells whether the application
    /// holds the handle of an offer the sink cannot take.
    fn accept_inner(
        mut self,
        sink: Sink,
        mode: AcceptMode,
        path: Option<PathBuf>,
        refused_handle: bool,
    ) -> Result<Arc<TransferShared>, TransferError> {
        self.answered = true;
        let engine = self.engine.clone();
        let mut fx = Effects::default();
        let mut refused = None;
        // The data an earlier memory download left, dropped once the lock is
        // released.
        let mut old_data = None;
        {
            let mut state = engine.0.state.lock();
            if !self.is_open(&state) {
                // The caller gets the failed handle back, so `last` shows it.
                if let Some(ep) = state.endpoints.get_mut(&self.endpoint) {
                    ep.show(&self.shared);
                }
                drop(state);
                if !self.shared.is_finished() {
                    self.shared
                        .set_status(TransferStatus::Failed(TransferError::Disconnected));
                }
                return Ok(self.shared.clone());
            }
            let t = Self::transfer(&mut state, self.endpoint, self.serial);
            let check = sink
                .check(t.body.files.len(), t.total)
                .and_then(|()| names::check_platform(&t.body).map_err(TransferError::Unsupported));
            // The transfer is the application's from here on, unless it is
            // refused and the application gets only the error.
            if check.is_ok() || refused_handle {
                t.exposed = true;
                if let Some(ep) = state.endpoints.get_mut(&self.endpoint) {
                    ep.last = Some(self.shared.clone());
                }
            }
            let t = Self::transfer(&mut state, self.endpoint, self.serial);
            if let Err(error) = check {
                let reason = error.to_string();
                if !refused_handle {
                    refused = Some(error.clone());
                }
                engine.reject_locked(
                    &mut state,
                    self.endpoint,
                    self.serial,
                    RejectKind::Rejected,
                    &reason,
                    Some(error),
                    &mut fx,
                );
            } else {
                t.phase = Phase::Receiving;
                t.sink = Some(sink);
                if let Some(path) = path {
                    t.shared.set_path(path);
                }
                if let Some(view) = state
                    .endpoints
                    .get(&self.endpoint)
                    .and_then(|ep| ep.view.as_ref())
                {
                    // This accept starts a transfer, so the data of the
                    // previous one goes; an accept that does not start one
                    // leaves it.
                    old_data = view.take_data();
                    view.set_kind_for(&self.shared, view::PENDING);
                }
                engine.emit(
                    &state,
                    self.endpoint,
                    &TransferFrame::Accept {
                        serial: self.serial,
                        mode,
                    },
                    &[],
                );
            }
        }
        engine.apply(fx);
        drop(old_data);
        match refused {
            Some(error) => Err(error),
            None => Ok(self.shared.clone()),
        }
    }

    /// Rejects the offer as `kind`; the handle, if the application holds
    /// one, ends with `local`.
    /// On a client endpoint the status returns to `Idle`.
    pub(crate) fn reject(mut self, kind: RejectKind, reason: &str, local: Option<TransferError>) {
        self.answered = true;
        self.reject_inner(kind, reason, local, true);
    }

    /// Fails the offer with `error` and returns the failed handle; a client
    /// endpoint shows the failure.
    #[cfg_attr(not(any(feature = "client", feature = "server")), allow(dead_code))]
    pub(crate) fn fail(mut self, error: TransferError) -> Arc<TransferShared> {
        self.answered = true;
        self.mark_exposed();
        let reason = error.to_string();
        self.reject_inner(RejectKind::Rejected, &reason, Some(error), false);
        self.shared.clone()
    }

    /// Rejects the offer if it is still open; `unshow` returns a client
    /// endpoint to `Idle` first, otherwise it shows the failure.
    fn reject_inner(
        &self,
        kind: RejectKind,
        reason: &str,
        local: Option<TransferError>,
        unshow: bool,
    ) {
        let mut fx = Effects::default();
        {
            let mut state = self.engine.0.state.lock();
            if self.is_open(&state) {
                if unshow
                    && let Some(view) = state
                        .endpoints
                        .get(&self.endpoint)
                        .and_then(|ep| ep.view.as_ref())
                {
                    view.unshow(&self.shared);
                }
                self.engine.reject_locked(
                    &mut state,
                    self.endpoint,
                    self.serial,
                    kind,
                    reason,
                    local,
                    &mut fx,
                );
            }
        }
        self.engine.apply(fx);
    }

    fn transfer(state: &mut State, endpoint: u64, serial: u32) -> &mut Transfer {
        Engine::current_mut(state, endpoint, serial).expect("checked by caller")
    }
}

impl Drop for OfferToken {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        if let Some(marker) = &self.defer {
            let mut defer = marker.lock();
            if defer.armed {
                defer.dropped = true;
                return;
            }
        }
        self.reject_inner(RejectKind::Rejected, NOT_ANSWERED, None, true);
    }
}

#[cfg_attr(not(feature = "server"), allow(dead_code))]
impl DeferredReject {
    /// Ends the deferral. An offer whose token was dropped unanswered
    /// meanwhile is rejected as `kind` with `reason`; from now on a drop
    /// rejects as usual.
    pub(crate) fn finish(&self, kind: RejectKind, reason: &str) {
        let dropped = {
            let mut defer = self.marker.lock();
            defer.armed = false;
            std::mem::take(&mut defer.dropped)
        };
        if dropped {
            self.token.reject_inner(kind, reason, None, true);
        }
    }
}

impl Drop for DeferredReject {
    fn drop(&mut self) {
        // Once finished this does nothing; otherwise the offer is not left
        // hanging.
        self.finish(RejectKind::Rejected, NOT_ANSWERED);
    }
}

#[cfg(any(feature = "server", feature = "python"))]
mod http;
#[cfg(any(feature = "server", feature = "python"))]
pub(crate) use http::HttpJob;
#[cfg(test)]
mod tests;
