//! Passive clients of the run loop, on in-memory connections.
//!
//! A gated connection lets a test decide when each of its frames is sent,
//! so a slow or stalled viewer is simulated exactly.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::*;
use crate::protocol::ClientHeader;
use crate::protocol::data::{DataHeader, DataType, HeaderUpdate};
use crate::protocol::image::{
    ImageHeader, ImageMultiHeader, ImageSetHeader, ImageType, ImageUpdateHeader,
};
use crate::server_core::net::transport::Incoming;
use crate::server_core::net::transport::memory::{self, MemoryClient, MemoryConnector};
use crate::server_core::passive::serve::PASSIVE_CLOSE_TIMEOUT;
use crate::server_core::passive::{Class, Mirror, Mirrored};
use crate::server_core::signals::{
    CLIENT_MESSAGE_ID, Claim, LOGGING_ID, ON_CONNECT_ID, ON_DISCONNECT_ID,
};
use crate::server_core::states::data::{Data, DataSlice};
use crate::server_core::states::image::common::ImageData;
use crate::server_core::states::image::multi::ImageMulti;

const DEADLINE: Duration = Duration::from_secs(5);
const HEARTBEAT: Heartbeat = Heartbeat {
    timeout: Duration::from_millis(400),
};

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

async fn until(within: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while !condition() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    true
}

/// The events of the server's callbacks and its log, as a consumer claims
/// them.
#[derive(Clone, Default)]
struct Recorded {
    events: Arc<parking_lot::Mutex<Vec<Event_>>>,
    /// While set, the recorder claims nothing and the events wait.
    paused: Arc<AtomicBool>,
}

#[derive(Clone, Debug, PartialEq)]
enum Event_ {
    Connect(u64),
    Disconnect(u64),
    /// An error report of a client.
    Message(u64),
    Log(u8, String),
    /// A change of another id.
    Other(u64),
}

impl Recorded {
    /// Claims every event of `signals` on a thread, until `stop` is set.
    fn start(signals: &SignalsManager, stop: Arc<AtomicBool>) -> Self {
        for id in [
            ON_CONNECT_ID,
            ON_DISCONNECT_ID,
            CLIENT_MESSAGE_ID,
            LOGGING_ID,
        ] {
            signals.set_register(id, true, false);
        }
        let recorded = Self::default();
        let (record, signals) = (recorded.clone(), signals.clone());
        std::thread::spawn(move || {
            let mut last = None;
            while !stop.load(Ordering::Acquire) {
                if record.paused.load(Ordering::Acquire) {
                    if let Some(id) = last.take() {
                        signals.release(id);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                let deadline = std::time::Instant::now() + Duration::from_millis(20);
                let Claim::Ready(id, value, _) = signals.claim(last.take(), Some(deadline)) else {
                    continue;
                };
                let client = || {
                    signals
                        .attachment(id)
                        .and_then(|attachment| attachment.downcast::<ClientInfo>().ok())
                        .map(|client| client.serial())
                        .unwrap()
                };
                let event = match id {
                    ON_CONNECT_ID => Event_::Connect(client()),
                    ON_DISCONNECT_ID => Event_::Disconnect(client()),
                    CLIENT_MESSAGE_ID => Event_::Message(client()),
                    LOGGING_ID => {
                        let (level, rest) = postcard::take_from_bytes::<u8>(&value).unwrap();
                        let (text, _) = postcard::take_from_bytes::<String>(rest).unwrap();
                        Event_::Log(level, text)
                    }
                    other => Event_::Other(other),
                };
                record.events.lock().push(event);
                last = Some(id);
            }
            if let Some(id) = last {
                signals.release(id);
            }
        });
        recorded
    }

    fn events(&self) -> Vec<Event_> {
        self.events.lock().clone()
    }

    /// The connect and disconnect events, in order.
    fn callbacks(&self) -> Vec<Event_> {
        self.events()
            .into_iter()
            .filter(|event| matches!(event, Event_::Connect(_) | Event_::Disconnect(_)))
            .collect()
    }

    fn logged(&self, level: u8, text: &str) -> usize {
        self.events()
            .iter()
            .filter(|event| matches!(event, Event_::Log(l, t) if *l == level && t.contains(text)))
            .count()
    }
}

/// A run loop that admits up to `max_passive` passive clients, with the
/// mirrored states `states`.
struct PassiveServer {
    hub: Arc<Hub>,
    connected: Arc<AtomicBool>,
    stop_event: Event,
    sender: MessageSender,
    signals: SignalsManager,
    recorded: Recorded,
    stop_recording: Arc<AtomicBool>,
    handle: JoinHandle<MessageReceiver>,
    passive_rt: tokio::runtime::Runtime,
    /// The mirrored states; the hub refers to them weakly.
    _states: Vec<Mirrored>,
}

impl PassiveServer {
    fn start(
        max_passive: usize,
        heartbeat: Option<Heartbeat>,
        states: impl FnOnce(&Arc<Hub>, &MessageSender, &Arc<AtomicBool>) -> Vec<Mirrored>,
    ) -> (Self, MemoryConnector) {
        Self::start_with(max_passive, heartbeat, Arc::default(), states)
    }

    fn start_with(
        max_passive: usize,
        heartbeat: Option<Heartbeat>,
        faults: Arc<SessionFaults>,
        states: impl FnOnce(&Arc<Hub>, &MessageSender, &Arc<AtomicBool>) -> Vec<Mirrored>,
    ) -> (Self, MemoryConnector) {
        let (listener, connector) = memory::listener();
        let (sender, rx) = MessageSender::new();
        let connected = Arc::new(AtomicBool::new(false));
        let hub = Hub::new();
        let states = states(&hub, &sender, &connected);
        hub.install(&states);
        let signals = SignalsManager::new();
        let stop_recording = Arc::new(AtomicBool::new(false));
        let recorded = Recorded::start(&signals, stop_recording.clone());
        let stop_event = Event::new();
        let passive_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let passive_handle = passive_rt.handle().clone();
        let handle = tokio::spawn(run(
            listener,
            rx,
            stop_event.clone(),
            Handshake {
                version: None,
                token: None,
                origins: Default::default(),
            },
            Arc::default(),
            Session {
                sender: sender.clone(),
                connected: connected.clone(),
                close: CloseSlot::default(),
                seat: Seat::default(),
                policy: ClientPolicy::Replace,
                request_timeout: Duration::from_secs(5),
                values: Default::default(),
                signals: signals.clone(),
                heartbeat,
                transfers: Engine::new(crate::file_transfer::engine::Side::Server, None),
                low_priority: false,
                passives: Some(hub.clone()),
                max_passive,
                passive_runtime: Some(passive_handle),
                faults: faults.clone(),
            },
        ));
        let server = Self {
            hub,
            connected,
            stop_event,
            sender,
            signals,
            recorded,
            stop_recording,
            handle,
            passive_rt,
            _states: states,
        };
        (server, connector)
    }

    /// The server's first close of every passive client, then the stop of
    /// its run loop, as `Server::stop` does them.
    fn begin_stop(&self) {
        self.hub
            .close_all(Close::new(close::SERVER_STOPPED, "server stopped"));
        self.connected.store(false, Ordering::Release);
        self.stop_event.set();
        self.sender.close();
    }

    /// Stops the server, as `Server::stop` does, and returns how long it
    /// took.
    async fn stop(self) -> Duration {
        let start = Instant::now();
        self.begin_stop();
        self.finish_stop().await;
        start.elapsed()
    }

    /// Waits for the run loop and its passive tasks to stop.
    async fn finish_stop(self) {
        let _rx = tokio::time::timeout(Duration::from_secs(10), self.handle)
            .await
            .expect("the server did not stop")
            .unwrap();
        let passive_rt = self.passive_rt;
        let _ = tokio::task::spawn_blocking(move || {
            passive_rt.shutdown_timeout(Duration::from_secs(1));
        })
        .await;
        // The callbacks queued before the stop returned reach the recorder.
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.stop_recording.store(true, Ordering::Release);
    }
}

/// A `u8` Data mirrored as state 0 of `hub`, holding `len` bytes.
fn data_state(
    hub: &Arc<Hub>,
    sender: &MessageSender,
    connected: &Arc<AtomicBool>,
    len: usize,
) -> Arc<Data> {
    let data = Data::mirrored(
        "root.data".into(),
        51,
        DataType::U8,
        None,
        sender.clone(),
        connected.clone(),
        Mirror::new(0, Some(hub.clone())),
    );
    let bytes = vec![3u8; len];
    let slice = DataSlice {
        bytes: &bytes,
        data_type: DataType::U8,
        header: None,
    };
    data.set(slice, false).unwrap();
    data
}

/// A passive handshake.
fn passive_handshake() -> Vec<u8> {
    crate::protocol::handshake_frame(PROTOCOL_VERSION, None, None, Role::Passive, "viewer")
}

/// Opens a passive connection, gated when `gate` is set.
fn connect_passive(connector: &MemoryConnector) -> MemoryClient {
    let client = connector.connect().unwrap();
    client
        .send
        .send(Incoming::Binary(passive_handshake().into()))
        .unwrap();
    client
}

fn connect_gated(connector: &MemoryConnector) -> (MemoryClient, Arc<tokio::sync::Semaphore>) {
    let (client, gate) = connector.connect_gated().unwrap();
    client
        .send
        .send(Incoming::Binary(passive_handshake().into()))
        .unwrap();
    (client, gate)
}

/// Bytes of a header a message carries in its payload.
fn update_len(update: &HeaderUpdate) -> u32 {
    match update {
        HeaderUpdate::Set(header) => header.size,
        HeaderUpdate::Keep => 0,
    }
}

/// Bytes of the payload of a `Data` message.
fn data_len(header: &DataHeader) -> u32 {
    match header {
        DataHeader::All(_, _, size, update) | DataHeader::End(_, _, size, update) => {
            size + update_len(update)
        }
        DataHeader::StartBatch(_, size) | DataHeader::Batch(size) => *size,
        DataHeader::Drain(.., update) | DataHeader::Clear(update) => update_len(update),
        DataHeader::Header(header) => header.size,
        DataHeader::Reset => 0,
    }
}

/// Bytes of the header in front of the pixels of an image message.
fn image_header_len(header: &ImageHeader) -> u32 {
    match header {
        ImageHeader::Set(ImageSetHeader::All(_, update) | ImageSetHeader::End(_, update), _)
        | ImageHeader::Update(
            ImageUpdateHeader::All(_, update) | ImageUpdateHeader::End(_, update),
            _,
        )
        | ImageHeader::Fill(_, _, update) => update_len(update),
        ImageHeader::Header(header) => header.size,
        _ => 0,
    }
}

fn acknowledge_frame(client: &MemoryClient) {
    let ack = postcard::to_stdvec(&ClientHeader::LaneAck).unwrap();
    client.send.send(Incoming::Binary(ack.into())).unwrap();
}

/// The headers of a frame.
fn headers(frame: &[u8]) -> Vec<ServerHeader> {
    let mut rest = frame;
    let mut headers = Vec::new();
    while !rest.is_empty() {
        let (header, after) = postcard::take_from_bytes::<ServerHeader>(rest).unwrap();
        let payload = match &header {
            ServerHeader::Data(_, header) => data_len(header),
            ServerHeader::ImageMulti(_, header) => match header {
                ImageMultiHeader::Modify(_, header, size) => image_header_len(header) + size,
                _ => 0,
            },
            ServerHeader::Update(_)
            | ServerHeader::Role(_)
            | ServerHeader::Heartbeat(_)
            | ServerHeader::LaneMark
            | ServerHeader::KeepAlive => 0,
            _ => panic!("unexpected message in a passive test"),
        };
        rest = &after[payload as usize..];
        headers.push(header);
    }
    headers
}

/// The runtime may shut down before a queued task runs even once. A seat
/// must always be freed, and only an announced client gets a disconnect.
#[tokio::test]
async fn dropping_an_unpolled_passive_task_releases_its_seat() {
    let hub = Hub::new();
    let signals = SignalsManager::new();
    signals.set_register(ON_CONNECT_ID, true, false);
    signals.set_register(ON_DISCONNECT_ID, true, false);

    for announced in [true, false] {
        let (_client, opened) = memory::pair().await;
        let info = ClientInfo::new(
            ClientInfo::next_serial(),
            opened.peer_addr,
            Role::Passive,
            String::new(),
        );
        let conn = hub.join(info);
        let task = serve::serve_task(Passive {
            conn: conn.clone(),
            hub: hub.clone(),
            sink: serve::PassiveSink(opened.sink),
            reader: SocketReader::new(serve::PassiveSource(opened.source)),
            heartbeat: None,
            signals: signals.clone(),
            faults: Arc::default(),
        });
        if announced {
            signals.on_connect(conn.info());
            conn.announced.store(true, Ordering::Release);
            conn.admitted.set();
        }
        drop(task);

        assert_eq!(hub.count(), 0);
        assert!(hub.infos().is_empty());
        assert!(conn.done.is_set());
        if announced {
            assert_eq!(signals.try_claim(None).unwrap().0, ON_CONNECT_ID);
            assert_eq!(
                signals.try_claim(Some(ON_CONNECT_ID)).unwrap().0,
                ON_DISCONNECT_ID
            );
            signals.release(ON_DISCONNECT_ID);
        }
        assert!(signals.try_claim(None).is_none());
    }
}

/// The placement of a client for every row of the plan's table.
#[test]
fn placement_follows_the_role_the_policy_and_the_limit() {
    use ClientPolicy::{Passive as ToPassive, Reject, Replace};
    let code = |placement: Placement| match placement {
        Placement::Active => "active",
        Placement::Passive => "passive",
        Placement::Refuse(close) if close.code == close::FULL => "full",
        Placement::Refuse(close) if close.code == close::BUSY => "busy",
        Placement::Refuse(_) => "other",
    };
    let cases = [
        // asked, approved, policy, seat taken, passives, max, placement
        (Role::Passive, false, Replace, false, 0, 0, "full"),
        (Role::Passive, true, Replace, false, 2, 2, "full"),
        (Role::Passive, false, Replace, true, 1, 2, "passive"),
        (Role::Active, false, Reject, false, 0, 0, "active"),
        (Role::Active, true, Reject, true, 0, 0, "active"),
        (Role::Active, false, Replace, true, 0, 0, "active"),
        (Role::Active, false, Reject, true, 0, 0, "busy"),
        (Role::Active, false, ToPassive, true, 0, 1, "passive"),
        (Role::Active, false, ToPassive, true, 1, 1, "full"),
        (Role::Active, true, ToPassive, true, 1, 1, "active"),
    ];
    for (asked, approved, policy, seat, passives, max, expected) in cases {
        let placement = place(asked, approved, policy, seat, passives, max);
        assert_eq!(
            code(placement),
            expected,
            "{asked:?} approved {approved} {policy:?} seat {seat} {passives}/{max}"
        );
    }
}

/// A passive client that leaves frees what it was still owed at once, also
/// while the run loop has nothing else to do.
#[test]
fn a_departed_passive_client_frees_its_entries_at_once() {
    block_on(async {
        let data = Arc::new(parking_lot::Mutex::new(None));
        let kept = data.clone();
        let (server, connector) = PassiveServer::start(1, None, move |hub, sender, c| {
            let data = data_state(hub, sender, c, 1 << 20);
            *kept.lock() = Some(data.clone());
            vec![(
                data as Arc<dyn crate::server_core::passive::PassiveSync>,
                Class::Bulk,
            )]
        });
        // A viewer that reads nothing, owed a large set.
        let (client, _gate) = connect_gated(&connector);
        assert!(until(DEADLINE, || server.hub.count() == 1).await);
        let conn = Arc::downgrade(&server.hub.conns()[0]);
        let bytes = vec![4u8; 1 << 20];
        let slice = DataSlice {
            bytes: &bytes,
            data_type: DataType::U8,
            header: None,
        };
        data.lock().as_ref().unwrap().set(slice, false).unwrap();

        drop(client);
        assert!(until(DEADLINE, || server.hub.count() == 0).await);
        assert!(
            until(Duration::from_secs(2), || conn.upgrade().is_none()).await,
            "the connection of a departed viewer is still held"
        );
        server.stop().await;
    });
}

/// A stop returns while a passive thread waits for a storage lock that a
/// reader holds, with a producer queued for it in between: a read callback
/// that stops the server would otherwise wait for itself.
#[test]
fn stop_returns_while_a_passive_thread_waits_for_a_storage_lock() {
    if crate::test_support::isolated() {
        return;
    }
    block_on(async {
        let data = Arc::new(parking_lot::Mutex::new(None));
        let kept = data.clone();
        let (server, connector) = PassiveServer::start(1, None, move |hub, sender, c| {
            let data = data_state(hub, sender, c, 16);
            *kept.lock() = Some(data.clone());
            vec![(
                data as Arc<dyn crate::server_core::passive::PassiveSync>,
                Class::Bulk,
            )]
        });
        let data = data.lock().clone().unwrap();
        // The read callback, then a set queued behind it, then a viewer
        // whose first snapshot queues behind the set.
        let (reading, done) = (Event::new(), Event::new());
        let reader = {
            let (data, reading, done) = (data.clone(), reading.clone(), done.clone());
            std::thread::spawn(move || {
                let _storage = data.storage.read();
                reading.set();
                done.wait();
            })
        };
        reading.wait_async().await;
        let producer = {
            let data = data.clone();
            std::thread::spawn(move || {
                let bytes = [5u8; 16];
                let slice = DataSlice {
                    bytes: &bytes,
                    data_type: DataType::U8,
                    header: None,
                };
                data.set(slice, false).unwrap();
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _client = connect_passive(&connector);
        assert!(until(DEADLINE, || server.hub.count() == 1).await);
        tokio::time::sleep(Duration::from_millis(100)).await;

        let took = server.stop().await;
        assert!(took < Duration::from_secs(3), "the stop took {took:?}");
        done.set();
        reader.join().unwrap();
        producer.join().unwrap();
    });
}

/// A passive thread whose snapshot waits for a storage lock, behind a
/// producer that waits behind a reader, still serves its connection: it
/// pings its client, and when the client leaves, the connection leaves the
/// hub and another viewer takes its place, all before the reader lets go.
#[test]
fn a_passive_client_waiting_for_a_storage_lock_can_leave() {
    if crate::test_support::isolated() {
        return;
    }
    block_on(async {
        let data = Arc::new(parking_lot::Mutex::new(None));
        let kept = data.clone();
        let (server, connector) =
            PassiveServer::start(1, Some(HEARTBEAT), move |hub, sender, c| {
                let data = data_state(hub, sender, c, 16);
                *kept.lock() = Some(data.clone());
                vec![(
                    data as Arc<dyn crate::server_core::passive::PassiveSync>,
                    Class::Bulk,
                )]
            });
        let data = data.lock().clone().unwrap();
        let (reading, done) = (Event::new(), Event::new());
        let reader = {
            let (data, reading, done) = (data.clone(), reading.clone(), done.clone());
            std::thread::spawn(move || {
                let _storage = data.storage.read();
                reading.set();
                done.wait();
            })
        };
        reading.wait_async().await;
        let producer = {
            let data = data.clone();
            std::thread::spawn(move || {
                let bytes = [5u8; 16];
                let slice = DataSlice {
                    bytes: &bytes,
                    data_type: DataType::U8,
                    header: None,
                };
                data.set(slice, false).unwrap();
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut client = connect_passive(&connector);
        assert!(until(DEADLINE, || server.hub.count() == 1).await);
        let first = server.hub.conns()[0].info().serial();

        // The role, then pings: the snapshot of the state is still owed.
        let mut pings = 0;
        let deadline = tokio::time::Instant::now() + DEADLINE;
        while pings < 2 {
            let frame = tokio::time::timeout_at(deadline, client.frames.recv()).await;
            match frame.expect("no ping while the snapshot waits") {
                Some(Outgoing::Ping) => {
                    pings += 1;
                    let _ = client.send.send(Incoming::KeepAlive);
                }
                Some(Outgoing::Binary(frame)) => assert!(
                    headers(&frame)
                        .iter()
                        .all(|header| !matches!(header, ServerHeader::Data(..))),
                    "a snapshot was built under a held storage lock"
                ),
                None => panic!("the connection ended"),
            }
        }

        drop(client);
        assert!(
            until(DEADLINE, || server.hub.count() == 0).await,
            "the departed viewer is still listed"
        );
        let _again = connect_passive(&connector);
        assert!(
            until(DEADLINE, || {
                let conns = server.hub.conns();
                conns.len() == 1 && conns[0].info().serial() != first
            })
            .await,
            "no other viewer took the slot"
        );
        assert!(!producer.is_finished(), "the reader let go");

        done.set();
        reader.join().unwrap();
        producer.join().unwrap();
        server.stop().await;
    });
}

/// A passive client admitted into the room another one leaves gets its
/// `on_connect` after the `on_disconnect` of the one that left: the
/// callbacks never show more passive clients than the server admits.
#[test]
fn a_viewer_taking_a_freed_slot_is_announced_after_the_one_that_left() {
    if crate::test_support::isolated() {
        return;
    }
    block_on(async {
        let faults = Arc::new(SessionFaults::default());
        let (server, connector) =
            PassiveServer::start_with(1, None, faults.clone(), |_, _, _| Vec::new());
        let first = connect_passive(&connector);
        assert!(until(DEADLINE, || server.recorded.callbacks().len() == 1).await);
        let gone = server.hub.infos()[0].serial();

        faults.passive.leaving.arm();
        drop(first);
        faults.passive.leaving.reached.wait_async().await;
        assert_eq!(server.hub.count(), 0);
        let _second = connect_passive(&connector);
        // The run loop admits the second viewer meanwhile, or waits to.
        tokio::time::sleep(Duration::from_millis(200)).await;
        faults.passive.leaving.release.set();

        assert!(until(DEADLINE, || server.recorded.callbacks().len() == 3).await);
        let callbacks = server.recorded.callbacks();
        assert_eq!(
            callbacks[..2],
            [Event_::Connect(gone), Event_::Disconnect(gone)]
        );
        assert!(matches!(callbacks[2], Event_::Connect(serial) if serial != gone));
        server.stop().await;
    });
}

/// A passive client gets its role first, then the snapshot of every state.
#[test]
fn a_passive_client_gets_its_role_and_the_states() {
    block_on(async {
        let (server, connector) = PassiveServer::start(1, Some(HEARTBEAT), |hub, sender, c| {
            vec![(
                data_state(hub, sender, c, 10) as Arc<dyn crate::server_core::passive::PassiveSync>,
                Class::Bulk,
            )]
        });
        let mut client = connect_passive(&connector);
        let Some(Outgoing::Binary(first)) = client.frames.recv().await else {
            panic!("no first frame");
        };
        assert!(matches!(
            headers(&first)[..],
            [
                ServerHeader::Role(Role::Passive),
                ServerHeader::Heartbeat(400)
            ]
        ));
        let Some(Outgoing::Binary(data)) = client.frames.recv().await else {
            panic!("no snapshot");
        };
        assert!(matches!(headers(&data)[0], ServerHeader::Data(51, _)));
        let Some(Outgoing::Binary(mark)) = client.frames.recv().await else {
            panic!("missing marker after the snapshot");
        };
        assert!(matches!(headers(&mark)[..], [ServerHeader::LaneMark]));
        acknowledge_frame(&client);
        assert_eq!(server.hub.count(), 1);
        assert!(!server.connected.load(Ordering::Acquire));
        server.stop().await;
        assert_eq!(
            client.closed().await.map(|close| close.code),
            Some(close::SERVER_STOPPED)
        );
    });
}

/// `on_connect` of a passive client is delivered once and before its
/// `on_disconnect`, which is delivered once: when the client leaves at
/// once, when the server stops while the run loop holds it, and when its
/// thread cannot build its runtime. Two passives admitted back to back get
/// their `on_connect` in admission order. A thread that cannot start queues
/// neither callback, and the client is told so.
#[test]
fn the_callbacks_of_a_passive_client_are_paired_and_ordered() {
    let paired = |recorded: &Recorded| {
        let callbacks = recorded.callbacks();
        assert_eq!(callbacks.len(), 2, "{callbacks:?}");
        let (Event_::Connect(a), Event_::Disconnect(b)) = (&callbacks[0], &callbacks[1]) else {
            panic!("{callbacks:?}");
        };
        assert_eq!(a, b);
    };
    // The peer leaves right after its handshake.
    block_on(async {
        let (server, connector) = PassiveServer::start(2, None, |_, _, _| Vec::new());
        drop(connect_passive(&connector));
        assert!(until(DEADLINE, || server.recorded.callbacks().len() == 2).await);
        let recorded = server.recorded.clone();
        server.stop().await;
        paired(&recorded);
    });
    // The server stops while the run loop holds the client.
    block_on(async {
        let faults = Arc::new(SessionFaults::default());
        faults.hold.store(true, Ordering::Release);
        let (server, connector) =
            PassiveServer::start_with(2, None, faults.clone(), |_, _, _| Vec::new());
        let mut client = connect_passive(&connector);
        faults.held.wait_async().await;
        server.begin_stop();
        faults.release.set();
        let recorded = server.recorded.clone();
        let start = Instant::now();
        server.finish_stop().await;
        assert!(start.elapsed() < Duration::from_secs(7));
        assert_eq!(
            client.closed().await.map(|close| close.code),
            Some(close::SERVER_STOPPED)
        );
        paired(&recorded);
    });
    // The thread cannot build its runtime.
    block_on(async {
        let faults = Arc::new(SessionFaults::default());
        faults.passive.fail_runtime.store(true, Ordering::Release);
        let (server, connector) = PassiveServer::start_with(2, None, faults, |_, _, _| Vec::new());
        let _client = connect_passive(&connector);
        assert!(until(DEADLINE, || server.recorded.callbacks().len() == 2).await);
        assert!(until(DEADLINE, || server.hub.count() == 0).await);
        let recorded = server.recorded.clone();
        server.stop().await;
        paired(&recorded);
    });
    // Two passive clients admitted back to back.
    block_on(async {
        let (server, connector) = PassiveServer::start(2, None, |_, _, _| Vec::new());
        let first = connect_passive(&connector);
        assert!(until(DEADLINE, || server.hub.count() == 1).await);
        let second = connect_passive(&connector);
        assert!(until(DEADLINE, || server.hub.count() == 2).await);
        let serials = server
            .hub
            .infos()
            .iter()
            .map(ClientInfo::serial)
            .collect::<Vec<_>>();
        assert!(until(DEADLINE, || server.recorded.callbacks().len() == 2).await);
        assert_eq!(
            server.recorded.callbacks(),
            [Event_::Connect(serials[0]), Event_::Connect(serials[1])]
        );
        drop((first, second));
        server.stop().await;
    });
    // The thread cannot start.
    block_on(async {
        let faults = Arc::new(SessionFaults::default());
        faults.fail_spawn.store(true, Ordering::Release);
        let (server, connector) = PassiveServer::start_with(2, None, faults, |_, _, _| Vec::new());
        let mut client = connect_passive(&connector);
        assert_eq!(
            client.closed().await.map(|close| close.code),
            Some(close::CLOSED_BY_SERVER)
        );
        assert_eq!(server.hub.count(), 0);
        let recorded = server.recorded.clone();
        server.stop().await;
        assert!(recorded.callbacks().is_empty());
        assert_eq!(recorded.logged(3, "failed to start the thread"), 1);
    });
}

/// A passive thread that panics cleans up after itself: the client is no
/// longer listed, its `on_disconnect` is delivered once, a second passive
/// client is unaffected, and the panic is reported when the thread is
/// joined.
#[test]
fn a_panicking_passive_thread_cleans_up() {
    block_on(async {
        let faults = Arc::new(SessionFaults::default());
        faults
            .passive
            .panic_first_turn
            .store(true, Ordering::Release);
        let (server, connector) =
            PassiveServer::start_with(2, None, faults.clone(), |hub, s, c| {
                vec![(
                    data_state(hub, s, c, 10) as Arc<dyn crate::server_core::passive::PassiveSync>,
                    Class::Bulk,
                )]
            });
        let panicking = connect_passive(&connector);
        assert!(until(DEADLINE, || server.recorded.callbacks().len() == 2).await);
        assert!(until(DEADLINE, || server.hub.count() == 0).await);
        // A detached reader would still accept reports after on_disconnect.
        tokio::time::timeout(DEADLINE, panicking.send.closed())
            .await
            .expect("reader survived the writer panic");
        faults
            .passive
            .panic_first_turn
            .store(false, Ordering::Release);
        let mut second = connect_passive(&connector);
        let Some(Outgoing::Binary(_)) = second.frames.recv().await else {
            panic!("the second passive client got nothing");
        };
        assert!(until(DEADLINE, || server.hub.count() == 1).await);
        let recorded = server.recorded.clone();
        let took = server.stop().await;
        assert!(took < Duration::from_secs(7), "{took:?}");
        assert_eq!(recorded.logged(3, "panicked"), 1);
        let disconnects = recorded
            .callbacks()
            .iter()
            .filter(|event| matches!(event, Event_::Disconnect(_)))
            .count();
        assert_eq!(disconnects, 2);
    });
}

/// A stop that races the admission of a passive client: the late client
/// still gets its stop request, and `stop` returns within its bound. Its
/// thread looks at the request before its first frame, which is still
/// waiting for the gate: the close frame 4007 goes first.
#[test]
fn a_passive_client_admitted_during_the_stop_is_stopped() {
    block_on(async {
        let faults = Arc::new(SessionFaults::default());
        faults.hold.store(true, Ordering::Release);
        faults.passive.starting.arm();
        let (server, connector) =
            PassiveServer::start_with(2, None, faults.clone(), |_, _, _| Vec::new());
        let (mut stalled, _gate) = connect_gated(&connector);
        faults.held.wait_async().await;
        let start = Instant::now();
        server.begin_stop();
        faults.release.set();
        // The run loop admits the client, then closes every passive client
        // once more; only then does the thread go on to its first frame.
        faults.passive.starting.reached.wait_async().await;
        let conn = server.hub.conns()[0].clone();
        assert!(until(DEADLINE, || conn.stop.is_set()).await);
        faults.passive.starting.release.set();
        let recorded = server.recorded.clone();
        server.finish_stop().await;
        assert!(start.elapsed() < Duration::from_secs(7));
        assert_eq!(
            stalled.closed().await.map(|close| close.code),
            Some(close::SERVER_STOPPED)
        );
        assert!(matches!(
            recorded.callbacks()[..],
            [Event_::Connect(_), Event_::Disconnect(_)]
        ));
    });
}

/// The other order of the race above: the late client's thread is already
/// sending its first frame into the stalled sink when its stop request
/// comes. The send is interrupted, so the connection is dropped without a
/// close frame, and `stop` still returns within its bound.
#[test]
fn a_passive_client_stopped_inside_its_first_frame_during_the_stop_is_dropped() {
    block_on(async {
        let faults = Arc::new(SessionFaults::default());
        faults.hold.store(true, Ordering::Release);
        faults.stopping.arm();
        let (server, connector) =
            PassiveServer::start_with(2, None, faults.clone(), |_, _, _| Vec::new());
        let (mut stalled, _gate) = connect_gated(&connector);
        faults.held.wait_async().await;
        let start = Instant::now();
        server.begin_stop();
        faults.release.set();
        // The run loop admitted the client and waits before it closes the
        // passive clients; the thread meanwhile sends its first frame.
        faults.stopping.reached.wait_async().await;
        faults.passive.sending.wait_async().await;
        let conn = server.hub.conns()[0].clone();
        assert!(!conn.stop.is_set());
        faults.stopping.release.set();
        let recorded = server.recorded.clone();
        server.finish_stop().await;
        assert!(start.elapsed() < Duration::from_secs(7));
        assert_eq!(stalled.closed().await.map(|close| close.code), None);
        assert!(matches!(
            recorded.callbacks()[..],
            [Event_::Connect(_), Event_::Disconnect(_)]
        ));
    });
}

/// A passive client whose sink blocks forever inside a frame: closing it
/// returns at once and it is gone well within the close timeout; a second
/// one does not hold up the stop, and its `on_disconnect` is queued before
/// the stop returns.
#[test]
fn stalled_passive_clients_are_dropped_on_disconnect_and_stop() {
    block_on(async {
        let (server, connector) = PassiveServer::start(2, None, |hub, s, c| {
            vec![(
                data_state(hub, s, c, 4 << 20) as Arc<dyn crate::server_core::passive::PassiveSync>,
                Class::Bulk,
            )]
        });
        let (first, first_gate) = connect_gated(&connector);
        // The first frame, then the data's first chunk blocks.
        first_gate.add_permits(1);
        assert!(until(DEADLINE, || server.hub.count() == 1).await);
        let serial = server.hub.infos()[0].serial();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let start = Instant::now();
        assert!(server.hub.close_one(
            serial,
            Close::new(
                close::CLOSED_BY_SERVER,
                "the server disconnected the client"
            )
        ));
        assert!(until(PASSIVE_CLOSE_TIMEOUT, || server.hub.count() == 0).await);
        assert!(start.elapsed() < PASSIVE_CLOSE_TIMEOUT);
        drop(first);

        let (_second, second_gate) = connect_gated(&connector);
        second_gate.add_permits(1);
        assert!(until(DEADLINE, || server.hub.count() == 1).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let recorded = server.recorded.clone();
        let took = server.stop().await;
        assert!(took < Duration::from_secs(7), "{took:?}");
        let disconnects = recorded
            .callbacks()
            .iter()
            .filter(|event| matches!(event, Event_::Disconnect(_)))
            .count();
        assert_eq!(disconnects, 2);
    });
}

/// A Data snapshot of 20 chunks sent one frame per 100 ms takes five times
/// the heartbeat timeout: a client that answers the pings stays, receives
/// it all, and a ping goes out between consecutive chunks. A client that
/// does not answer is dropped after the timeout.
#[test]
fn pings_go_out_during_a_long_snapshot() {
    for answers in [true, false] {
        block_on(async move {
            let (server, connector) = PassiveServer::start(1, Some(HEARTBEAT), |hub, s, c| {
                let len = 20 * crate::protocol::TRANSFER_CHUNK_SIZE;
                vec![(
                    data_state(hub, s, c, len) as Arc<dyn crate::server_core::passive::PassiveSync>,
                    Class::Bulk,
                )]
            });
            let (mut client, gate) = connect_gated(&connector);
            let releasing = tokio::spawn(async move {
                loop {
                    gate.add_permits(1);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
            let mut sequence = Vec::new();
            let end = loop {
                let frame = tokio::time::timeout(Duration::from_secs(10), client.frames.recv())
                    .await
                    .expect("the client heard nothing");
                match frame {
                    None => break false,
                    Some(Outgoing::Ping) => {
                        sequence.push('p');
                        if answers {
                            let _ = client.send.send(Incoming::KeepAlive);
                        }
                    }
                    Some(Outgoing::Binary(frame)) => {
                        if matches!(headers(&frame)[..], [ServerHeader::LaneMark]) {
                            if answers {
                                acknowledge_frame(&client);
                            }
                            continue;
                        }
                        let done = headers(&frame).iter().any(|header| {
                            matches!(
                                header,
                                ServerHeader::Data(_, crate::protocol::data::DataHeader::End(..))
                            )
                        });
                        sequence.push(if done { 'e' } else { 'f' });
                        if done {
                            break true;
                        }
                    }
                }
            };
            releasing.abort();
            if answers {
                assert!(end, "{sequence:?}");
                let chunks = sequence
                    .iter()
                    .collect::<String>()
                    .split(['f', 'e'])
                    .skip(2)
                    .filter(|gap| !gap.is_empty())
                    .count();
                assert!(chunks >= 18, "pings between chunks: {sequence:?}");
                assert_eq!(server.hub.count(), 1);
            } else {
                assert!(!end, "a silent client got the whole snapshot");
                assert!(until(DEADLINE, || server.hub.count() == 0).await);
            }
            server.stop().await;
        });
    }
}

/// A passive client that leaves in the middle of a frame: its thread ends,
/// its `on_disconnect` is delivered once, and a change queued in the
/// signals before, as one of the active client's, is still delivered.
#[test]
fn a_passive_client_leaving_mid_frame_touches_nothing_of_the_active_one() {
    block_on(async {
        let (server, connector) = PassiveServer::start(1, None, |hub, s, c| {
            vec![(
                data_state(hub, s, c, 4 << 20) as Arc<dyn crate::server_core::passive::PassiveSync>,
                Class::Bulk,
            )]
        });
        // Nothing is delivered until the passive client is gone.
        server.recorded.paused.store(true, Ordering::Release);
        server.signals.set_register(99, true, false);
        server.signals.set(99, Bytes::from_static(b"pending"));
        let (client, gate) = connect_gated(&connector);
        gate.add_permits(1);
        assert!(until(DEADLINE, || server.hub.count() == 1).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(client);
        assert!(until(DEADLINE, || server.hub.count() == 0).await);
        // The thread queues its `on_disconnect` right after it leaves.
        tokio::time::sleep(Duration::from_millis(50)).await;
        server.recorded.paused.store(false, Ordering::Release);
        assert!(until(DEADLINE, || server.recorded.callbacks().len() == 2).await);
        assert!(
            until(DEADLINE, || server
                .recorded
                .events()
                .contains(&Event_::Other(99)))
            .await,
            "the change queued before was dropped"
        );
        server.stop().await;
    });
}

/// What a passive client sends besides error reports is dropped; the first
/// of each kind is a warning naming the client, repeats are only counted and
/// reported once, when the connection ends, however many there are. Its
/// error reports reach the client-message callbacks.
#[test]
fn writes_of_a_passive_client_are_dropped_and_warned_once_per_kind() {
    block_on(async {
        const FRAMES: usize = 500;
        let (server, connector) = PassiveServer::start(1, None, |_, _, _| Vec::new());
        let mut client = connect_passive(&connector);
        let Some(Outgoing::Binary(_)) = client.frames.recv().await else {
            panic!("no first frame");
        };
        let mut writes = Vec::new();
        for header in [
            ClientHeader::Value(1, 1, false, 0),
            ClientHeader::Signal(1, 1, 0),
            ClientHeader::Ack(1),
            ClientHeader::Request(1, 1, 1, 0),
        ] {
            writes.extend(postcard::to_stdvec(&header).unwrap());
        }
        for _ in 0..FRAMES {
            client
                .send
                .send(Incoming::Binary(writes.clone().into()))
                .unwrap();
        }
        let mut report = postcard::to_stdvec(&ClientHeader::Message(4)).unwrap();
        report.extend(b"oops");
        client.send.send(Incoming::Binary(report.into())).unwrap();
        let serial = server.hub.infos()[0].serial();
        assert!(
            until(DEADLINE, || server
                .recorded
                .events()
                .contains(&Event_::Message(serial)))
            .await
        );
        assert!(
            until(DEADLINE, || server
                .recorded
                .logged(2, "from the passive client memory")
                == 4)
            .await
        );
        assert_eq!(server.hub.count(), 1);
        drop(client);
        assert!(until(DEADLINE, || server.hub.count() == 0).await);
        let later = 4 * (FRAMES - 1);
        assert!(
            until(DEADLINE, || server
                .recorded
                .logged(2, &format!("dropped {later} more messages"))
                == 1)
            .await,
            "{:?}",
            server.recorded.events()
        );
        assert_eq!(server.recorded.logged(0, "dropped"), 0);
        assert_eq!(
            server.recorded.logged(2, "from the passive client memory"),
            5
        );
        server.stop().await;
    });
}

/// Error reports of a passive client wait in the callback queue only up to
/// a bound, for the client-message callback as for the log consumer without
/// one: the rest is dropped with one warning and counted, and a report of
/// the active client is still delivered once the consumer goes on.
#[test]
fn waiting_error_reports_of_a_passive_client_are_bounded() {
    use crate::server_core::passive::MAX_WAITING_REPORTS;
    const REPORTS: usize = 200;
    block_on(async {
        for logged in [false, true] {
            let (server, connector) = PassiveServer::start(1, None, |_, _, _| Vec::new());
            if logged {
                server.signals.set_register(CLIENT_MESSAGE_ID, false, false);
            }
            server.recorded.paused.store(true, Ordering::Release);
            let mut viewer = connect_passive(&connector);
            let Some(Outgoing::Binary(_)) = viewer.frames.recv().await else {
                panic!("no first frame");
            };
            let conn = server.hub.conns()[0].clone();
            let mut reports = Vec::new();
            for _ in 0..REPORTS {
                reports.extend(postcard::to_stdvec(&ClientHeader::Message(7)).unwrap());
                reports.extend(postcard::to_stdvec("viewer").unwrap());
            }
            viewer.send.send(Incoming::Binary(reports.into())).unwrap();
            assert!(
                until(DEADLINE, || conn.dropped_reports()
                    == (REPORTS - MAX_WAITING_REPORTS) as u64)
                .await,
                "logged: {logged}, dropped: {}",
                conn.dropped_reports()
            );
            assert_eq!(
                conn.waiting_reports(),
                MAX_WAITING_REPORTS,
                "logged: {logged}"
            );

            let active = connector.connect().unwrap();
            let handshake = crate::protocol::handshake_frame(
                PROTOCOL_VERSION,
                None,
                None,
                Role::Active,
                "operator",
            );
            active
                .send
                .send(Incoming::Binary(handshake.into()))
                .unwrap();
            assert!(until(DEADLINE, || server.connected.load(Ordering::Acquire)).await);
            let mut report = postcard::to_stdvec(&ClientHeader::Message(9)).unwrap();
            report.extend(postcard::to_stdvec("operator").unwrap());
            active.send.send(Incoming::Binary(report.into())).unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;

            server.recorded.paused.store(false, Ordering::Release);
            let viewer_serial = conn.info().serial();
            let delivered = |client: &str| {
                let events = server.recorded.events();
                match logged {
                    false => events
                        .iter()
                        .filter(|event| match event {
                            Event_::Message(serial) => {
                                (*serial == viewer_serial) == (client == "viewer")
                            }
                            _ => false,
                        })
                        .count(),
                    true => server.recorded.logged(2, &format!("reported: {client}")),
                }
            };
            assert!(
                until(DEADLINE, || delivered("operator") == 1).await,
                "the active client's report (logged: {logged})"
            );
            assert!(until(DEADLINE, || conn.waiting_reports() == 0).await);
            assert_eq!(delivered("viewer"), MAX_WAITING_REPORTS, "logged: {logged}");
            let warning = "dropped an error report of the passive client";
            assert_eq!(server.recorded.logged(2, warning), 1, "logged: {logged}");

            drop(viewer);
            assert!(until(DEADLINE, || server.hub.count() == 0).await);
            let total = format!("{} in all", REPORTS - MAX_WAITING_REPORTS);
            assert!(
                until(DEADLINE, || server.recorded.logged(2, &total) == 1).await,
                "{:?}",
                server.recorded.events()
            );
            drop(active);
            server.stop().await;
        }
    });
}

/// An error report of `len` payload bytes, a string as a client sends it.
fn report_of(len: usize) -> Vec<u8> {
    // The string's length prefix takes one to three bytes.
    let text = (1..=3)
        .map(|prefix| postcard::to_stdvec(&"r".repeat(len - prefix)).unwrap())
        .find(|text| text.len() == len)
        .unwrap();
    let mut report = postcard::to_stdvec(&ClientHeader::Message(len as u32)).unwrap();
    report.extend(text);
    report
}

/// Connects a viewer to a server that admits one, waits for its first
/// frame, sends `frame`, waits until `dropped` of its reports were dropped
/// and `waiting` reports of all viewers wait, and lets it leave.
async fn report_and_leave(
    server: &PassiveServer,
    connector: &MemoryConnector,
    frame: Vec<u8>,
    dropped: u64,
    waiting: usize,
) {
    let mut viewer = connect_passive(connector);
    let Some(Outgoing::Binary(_)) = viewer.frames.recv().await else {
        panic!("no first frame");
    };
    let conn = server.hub.conns()[0].clone();
    viewer.send.send(Incoming::Binary(frame.into())).unwrap();
    assert!(
        until(DEADLINE, || conn.dropped_reports() == dropped
            && server.hub.waiting_reports().0 == waiting)
        .await,
        "expected {dropped} dropped and {waiting} waiting, got {} and {}",
        conn.dropped_reports(),
        server.hub.waiting_reports().0
    );
    drop(viewer);
    assert!(until(DEADLINE, || server.hub.count() == 0).await);
}

/// Error reports outlive their connection, so viewers that reconnect while
/// the consumer is stalled share one server-wide bound, by count and by
/// bytes, besides each connection's own.
#[test]
fn waiting_error_reports_of_reconnecting_viewers_are_bounded() {
    use crate::server_core::passive::{
        MAX_ALL_WAITING_REPORT_BYTES, MAX_ALL_WAITING_REPORTS, MAX_WAITING_REPORTS,
    };
    const REPORTS: usize = 200;
    block_on(async {
        let (server, connector) = PassiveServer::start(1, None, |_, _, _| Vec::new());
        server.recorded.paused.store(true, Ordering::Release);
        let mut reports = Vec::new();
        for _ in 0..REPORTS {
            reports.extend(report_of(8));
        }
        let mut waiting = 0;
        for _ in 0..MAX_ALL_WAITING_REPORTS / MAX_WAITING_REPORTS + 2 {
            let accepted = MAX_WAITING_REPORTS.min(MAX_ALL_WAITING_REPORTS - waiting);
            waiting += accepted;
            let dropped = (REPORTS - accepted) as u64;
            report_and_leave(&server, &connector, reports.clone(), dropped, waiting).await;
            let (count, bytes) = server.hub.waiting_reports();
            assert_eq!(count, waiting);
            assert!(count <= MAX_ALL_WAITING_REPORTS);
            assert!(bytes <= MAX_ALL_WAITING_REPORT_BYTES);
        }
        assert_eq!(waiting, MAX_ALL_WAITING_REPORTS);
        server.recorded.paused.store(false, Ordering::Release);
        assert!(until(DEADLINE, || server.hub.waiting_reports() == (0, 0)).await);
        server.stop().await;
    });
}

/// A report larger than a connection's byte bound is dropped and counted,
/// one at the bound is accepted; reports of viewers that left fill the
/// server-wide byte bound, and the next one beyond it is dropped.
#[test]
fn waiting_error_reports_are_bounded_by_bytes() {
    use crate::server_core::passive::{MAX_ALL_WAITING_REPORT_BYTES, MAX_WAITING_REPORT_BYTES};
    block_on(async {
        let (server, connector) = PassiveServer::start(1, None, |_, _, _| Vec::new());
        server.recorded.paused.store(true, Ordering::Release);
        let mut frame = report_of(MAX_WAITING_REPORT_BYTES + 1);
        frame.extend(report_of(MAX_WAITING_REPORT_BYTES));
        report_and_leave(&server, &connector, frame, 1, 1).await;
        assert_eq!(server.hub.waiting_reports(), (1, MAX_WAITING_REPORT_BYTES));

        let fitting = MAX_ALL_WAITING_REPORT_BYTES / MAX_WAITING_REPORT_BYTES;
        for waiting in 2..=fitting {
            let report = report_of(MAX_WAITING_REPORT_BYTES);
            report_and_leave(&server, &connector, report, 0, waiting).await;
        }
        let report = report_of(MAX_WAITING_REPORT_BYTES);
        report_and_leave(&server, &connector, report, 1, fitting).await;
        assert_eq!(
            server.hub.waiting_reports(),
            (fitting, MAX_ALL_WAITING_REPORT_BYTES)
        );
        server.recorded.paused.store(false, Ordering::Release);
        assert!(until(DEADLINE, || server.hub.waiting_reports() == (0, 0)).await);
        server.stop().await;
    });
}

/// A repaint reaches every passive client; of several pending ones, the
/// client gets one with the shortest delay.
#[test]
fn a_repaint_reaches_passive_clients_once_with_the_shortest_delay() {
    block_on(async {
        let (server, connector) = PassiveServer::start(2, None, |_, _, _| Vec::new());
        let mut free = connect_passive(&connector);
        let (mut gated, gate) = connect_gated(&connector);
        assert!(until(DEADLINE, || server.hub.count() == 2).await);
        let Some(Outgoing::Binary(_)) = free.frames.recv().await else {
            panic!("no first frame");
        };
        server.hub.repaint(0.5);
        let Some(Outgoing::Binary(frame)) = free.frames.recv().await else {
            panic!("no repaint");
        };
        assert!(matches!(headers(&frame)[..], [ServerHeader::Update(delay)] if delay == 0.5));

        // The gated client is still at its first frame while three requests
        // arrive.
        server.hub.repaint(0.7);
        server.hub.repaint(0.2);
        gate.add_permits(10);
        let mut updates = Vec::new();
        while let Ok(Some(Outgoing::Binary(frame))) =
            tokio::time::timeout(Duration::from_millis(300), gated.frames.recv()).await
        {
            for header in headers(&frame) {
                if let ServerHeader::Update(delay) = header {
                    updates.push(delay);
                }
            }
        }
        assert_eq!(updates, [0.2]);
        server.stop().await;
    });
}

/// A passive client that joins an image collection of 20 keys of 1 MiB
/// gets the reset and then one key per turn: its thread never holds more
/// than one key's encoding, and it ends with every image.
#[test]
fn a_keyed_join_never_holds_the_whole_collection() {
    block_on(async {
        let (server, connector) = PassiveServer::start(1, None, |hub, sender, connected| {
            let images = ImageMulti::mirrored(
                "root.images".into(),
                16,
                None,
                sender.clone(),
                connected.clone(),
                Mirror::new(0, Some(hub.clone())),
            );
            let pixels = vec![9u8; 1 << 20];
            for key in 0..20 {
                let image = ImageData::packed(&pixels, [1024, 1024], ImageType::Gray);
                images.set_image(key, image, None, false).unwrap();
            }
            vec![(
                images as Arc<dyn crate::server_core::passive::PassiveSync>,
                Class::Bulk,
            )]
        });
        let mut client = connect_passive(&connector);
        let mut keys = std::collections::BTreeSet::new();
        while keys.len() < 20 {
            let Some(Outgoing::Binary(frame)) =
                tokio::time::timeout(DEADLINE, client.frames.recv())
                    .await
                    .unwrap()
            else {
                panic!("the client lost its connection");
            };
            for header in headers(&frame) {
                if matches!(header, ServerHeader::LaneMark) {
                    acknowledge_frame(&client);
                }
                if let ServerHeader::ImageMulti(
                    _,
                    crate::protocol::image::ImageMultiHeader::Modify(key, ..),
                ) = header
                {
                    keys.insert(key);
                }
            }
        }
        let peak = server.hub.stats.counts().peak_in_flight;
        assert!(peak < (1 << 20) + 4096, "the thread held {peak} bytes");
        server.stop().await;
    });
}

/// The socket stays writable even when the viewer stops processing frames.
/// Its private credit window must close before it takes more state.
#[test]
fn an_unacknowledged_viewer_resumes_at_the_latest_repaint() {
    async fn receive(client: &mut MemoryClient) -> ServerHeader {
        let Some(Outgoing::Binary(frame)) = tokio::time::timeout(DEADLINE, client.frames.recv())
            .await
            .unwrap()
        else {
            panic!("missing frame")
        };
        let mut decoded = headers(&frame);
        assert_eq!(decoded.len(), 1);
        decoded.pop().unwrap()
    }
    block_on(async {
        let (server, connector) = PassiveServer::start(2, None, |_, _, _| Vec::new());
        let mut slow = connect_passive(&connector);
        let mut fast = connect_passive(&connector);
        for c in [&mut slow, &mut fast] {
            assert!(matches!(
                receive(c).await,
                ServerHeader::Role(Role::Passive)
            ));
        }
        for i in 1..=10 {
            server.hub.repaint(1.0 / i as f32);
            assert!(
                matches!(receive(&mut fast).await, ServerHeader::Update(delay) if delay == 1.0/i as f32)
            );
            assert!(matches!(receive(&mut fast).await, ServerHeader::LaneMark));
            acknowledge_frame(&fast);
            if i <= 3 {
                assert!(matches!(receive(&mut slow).await, ServerHeader::Update(_)));
                assert!(matches!(receive(&mut slow).await, ServerHeader::LaneMark));
            }
        }
        assert!(slow.frames.try_recv().is_err());
        acknowledge_frame(&slow);
        assert!(matches!(receive(&mut slow).await,ServerHeader::Update(delay) if delay == 0.1));
        server.stop().await;
    });
}

/// A small key must not cost its own network round trip. Each update frame
/// can hold up to MAX_MSG_COUNT protocol messages, including the reset.
#[test]
fn a_thousand_small_keys_join_in_four_frames() {
    block_on(async {
        let (server, connector) = PassiveServer::start(1, None, |hub, sender, connected| {
            let images = ImageMulti::mirrored(
                "root.images".into(),
                16,
                None,
                sender.clone(),
                connected.clone(),
                Mirror::new(0, Some(hub.clone())),
            );
            for key in 0..1000 {
                images
                    .set_image(
                        key,
                        ImageData::packed(&[9; 4], [2, 2], ImageType::Gray),
                        None,
                        false,
                    )
                    .unwrap();
            }
            vec![(
                images as Arc<dyn crate::server_core::passive::PassiveSync>,
                Class::Bulk,
            )]
        });
        let mut client = connect_passive(&connector);
        let mut keys = Vec::new();
        let mut frames = 0;
        let mut resets = 0;
        while keys.len() < 1000 {
            let Some(Outgoing::Binary(frame)) =
                tokio::time::timeout(DEADLINE, client.frames.recv())
                    .await
                    .unwrap()
            else {
                panic!("missing frame")
            };
            let messages = headers(&frame);
            if matches!(messages[0], ServerHeader::ImageMulti(..)) {
                frames += 1;
            }
            for header in messages {
                match header {
                    ServerHeader::LaneMark => acknowledge_frame(&client),
                    ServerHeader::Role(Role::Passive) => (),
                    ServerHeader::ImageMulti(_, ImageMultiHeader::Reset) => resets += 1,
                    ServerHeader::ImageMulti(_, ImageMultiHeader::Modify(key, ..)) => {
                        keys.push(key)
                    }
                    _ => panic!("unexpected header"),
                }
            }
        }
        assert_eq!(resets, 1);
        assert_eq!(keys, (0..1000).collect::<Vec<_>>());
        assert_eq!(frames, 1001usize.div_ceil(crate::protocol::MAX_MSG_COUNT));
        server.stop().await;
    });
}
