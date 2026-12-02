//! An active client and passive clients of one server, over real sockets.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::*;
use crate::server::{Role, TransferError as ServerTransferError};
use crate::{
    ClientBuilder, CloseReason, ConnectionState, RequestError, RequestStatus, TransferError,
    TransferStatus,
};

struct ViewerState {
    value: crate::Value<i32>,
    data: crate::Data<u8>,
    take: crate::DataTake<u8>,
    request: crate::Request<i32, i32>,
    upload: crate::Upload<()>,
    _download: crate::Download<()>,
    _query: crate::Query<i32, i32>,
    image: crate::Image<u64>,
}

impl crate::State for ViewerState {
    const NAME: &'static str = "ViewerState";

    fn new(c: &mut impl crate::StatesCreator) -> Self {
        Self {
            value: c.value("value", 0),
            data: c.data("data"),
            take: c.data_take("take"),
            request: c.request("request"),
            upload: c.upload("upload"),
            _download: c.download("download"),
            _query: c.query("query"),
            image: c.image("image"),
        }
    }
}

/// The server side of [`ViewerState`].
struct Served {
    server: StateServer,
    value: crate::server::Value<i32>,
    data: crate::server::Data<u8>,
    take: crate::server::DataTake<u8>,
    query: crate::server::Query<i32, i32>,
    download: crate::server::Download<()>,
    _request: crate::server::Request<i32, i32>,
    _upload: crate::server::Upload<()>,
    image: crate::server::Image<u64>,
    port: u16,
}

fn free_port() -> u16 {
    std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn wait(label: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out: {label}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// A started server for [`ViewerState`] admitting `max_passive` passive
/// clients.
fn serve(mut options: ServerOptions, max_passive: usize) -> Served {
    options.max_passive_clients = max_passive;
    let server = StateServer::with_options(options).unwrap();
    let served = Served {
        value: crate::server::Value::new(&server, "root.value", 0, false).unwrap(),
        data: crate::server::Data::new(&server, "root.data", false).unwrap(),
        take: crate::server::DataTake::new(&server, "root.take", false).unwrap(),
        _request: crate::server::Request::new(&server, "root.request").unwrap(),
        _upload: crate::server::Upload::new(&server, "root.upload").unwrap(),
        download: crate::server::Download::new(&server, "root.download").unwrap(),
        query: crate::server::Query::new(&server, "root.query", 4).unwrap(),
        image: crate::server::Image::new(&server, "root.image", false).unwrap(),
        port: free_port(),
        server,
    };
    served.server.finalize().unwrap();
    served
        .server
        .start(served.port, Some(Ipv4Addr::LOCALHOST), None)
        .unwrap();
    served
}

/// A client connected in `role`, described as `description`.
fn connect(port: u16, role: Role, description: &str) -> (ViewerState, crate::Client) {
    let (state, client) = ClientBuilder::<ViewerState>::new(egui::Context::default(), port)
        .description(description)
        .build();
    client.connect_as(role);
    wait(description, || {
        client.get_state() == ConnectionState::Connected
    });
    assert_eq!(client.role(), role, "{description}");
    (state, client)
}

/// The connect and disconnect callbacks of a server, in order.
struct Callbacks {
    events: mpsc::Receiver<(&'static str, ClientInfo)>,
    _handles: [CallbackHandle; 2],
}

impl Callbacks {
    fn record(server: &StateServer) -> Self {
        let (sender, events) = mpsc::channel();
        let connect = sender.clone();
        let handles = [
            server.on_connect(move |client| {
                let _ = connect.send(("connect", client));
            }),
            server.on_disconnect(move |client| {
                let _ = sender.send(("disconnect", client));
            }),
        ];
        Self {
            events,
            _handles: handles,
        }
    }

    fn next(&self) -> (&'static str, ClientInfo) {
        self.events.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    fn none_within(&self, within: Duration) -> bool {
        self.events.recv_timeout(within).is_err()
    }
}

/// An active client of the raw protocol: it records every value and the
/// data's elements it receives, and acknowledges the data transfers.
struct RawActive(tokio_tungstenite::tungstenite::WebSocket<std::net::TcpStream>);

impl RawActive {
    fn connect(port: u16) -> Self {
        use tokio_tungstenite::tungstenite::{self, Message};
        let stream = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let (mut socket, _) =
            tungstenite::client(format!("ws://127.0.0.1:{port}"), stream).unwrap();
        let handshake = crate::protocol::handshake_frame(
            crate::PROTOCOL_VERSION,
            None,
            None,
            Role::Active,
            "operator",
        );
        socket.send(Message::Binary(handshake.into())).unwrap();
        Self(socket)
    }

    /// Reads until `done` says so, recording every value in `values` and
    /// applying every data change to `data`.
    fn read(
        &mut self,
        values: &mut Vec<i32>,
        data: &mut Vec<u8>,
        done: impl Fn(&[i32], &[u8]) -> bool,
    ) {
        use crate::protocol::data::{DataHeader, TransportType};
        use crate::protocol::{ClientHeader, ServerHeader};
        use tokio_tungstenite::tungstenite::Message;
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(values, data) {
            assert!(Instant::now() < deadline, "the active client stalled");
            let Message::Binary(frame) = self.0.read().unwrap() else {
                continue;
            };
            let mut rest = &frame[..];
            let mut acks = Vec::new();
            while !rest.is_empty() {
                let (header, size) = ServerHeader::deserialize(rest).unwrap();
                let skip = size + header.header_len() as usize;
                let end = skip + header.payload_len() as usize;
                let payload = &rest[skip..end];
                match header {
                    ServerHeader::Value(..) => {
                        values.push(postcard::from_bytes(payload).unwrap());
                    }
                    ServerHeader::Data(id, DataHeader::All(_, transport, ..)) => {
                        match transport {
                            TransportType::Set(_) => *data = payload.to_vec(),
                            TransportType::Add(_) => data.extend_from_slice(payload),
                            TransportType::Replace(..) => panic!("no replace in this test"),
                        }
                        acks.push(id);
                    }
                    _ => {}
                }
                rest = &rest[end..];
            }
            for id in acks {
                let ack = postcard::to_stdvec(&ClientHeader::Ack(id)).unwrap();
                self.0.send(Message::Binary(ack.into())).unwrap();
            }
        }
    }
}

/// A passive client that joins during a burst of changes ends with the
/// server's value and buffer, each `add` applied once; the active client
/// receives every value of the burst, in order, and every `add`.
#[test]
fn a_passive_client_joins_during_a_burst() {
    if crate::test_support::isolated() {
        return;
    }
    const SETS: i32 = 3000;
    let served = serve(ServerOptions::new(), 1);
    served.data.set(&[], false).unwrap();
    let mut active = RawActive::connect(served.port);
    let (mut values, mut data) = (Vec::new(), Vec::new());
    // The synchronization: the value and the empty data.
    active.read(&mut values, &mut data, |values, _| !values.is_empty());
    let producer = {
        let (value, data) = (served.value.clone(), served.data.clone());
        thread::spawn(move || {
            let mut buffer = Vec::new();
            for i in 0..SETS {
                value.set(i).unwrap();
                data.add(&[i as u8], false).unwrap();
                buffer.push(i as u8);
                if i % 100 == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            buffer
        })
    };
    let reader = thread::spawn(move || {
        active.read(&mut values, &mut data, |values, data| {
            values.last() == Some(&(SETS - 1)) && data.len() == SETS as usize
        });
        (values, data, active)
    });
    thread::sleep(Duration::from_millis(5));
    let (passive, _passive_client) = connect(served.port, Role::Passive, "viewer");
    let buffer = producer.join().unwrap();
    let (values, data, _active) = reader.join().unwrap();
    // The synchronized value, then every value set, in order.
    assert_eq!(values[1..], (0..SETS).collect::<Vec<_>>()[..]);
    assert_eq!(data, buffer, "the active client's adds");
    wait("the passive value", || passive.value.get() == SETS - 1);
    wait("the passive buffer", || {
        passive.data.get().as_deref() == Some(&buffer[..])
    });
    served.server.stop();
}

/// Replacing the active client leaves the passive ones connected, with no
/// callbacks for them, and they keep receiving.
#[test]
fn passive_clients_stay_when_the_active_one_is_replaced() {
    if crate::test_support::isolated() {
        return;
    }
    let served = serve(ServerOptions::new(), 2);
    let callbacks = Callbacks::record(&served.server);
    let (_first, first) = connect(served.port, Role::Active, "first");
    let passives = [
        connect(served.port, Role::Passive, "viewer 1"),
        connect(served.port, Role::Passive, "viewer 2"),
    ];
    for _ in 0..3 {
        assert_eq!(callbacks.next().0, "connect");
    }
    let (_second, _second_client) = connect(served.port, Role::Active, "second");
    wait("replaced", || {
        first.get_state() == ConnectionState::Disconnected
    });
    assert_eq!(first.last_reason(), Some(CloseReason::Replaced));
    // The replaced client's disconnect is queued before the new client's
    // connect, and the callbacks run in that order.
    let events = [callbacks.next(), callbacks.next()];
    assert_eq!(
        (events[0].0, events[0].1.description()),
        ("disconnect", "first")
    );
    assert_eq!(
        (events[1].0, events[1].1.description()),
        ("connect", "second")
    );
    assert!(callbacks.none_within(Duration::from_millis(300)));

    served.value.set(42).unwrap();
    for (state, client) in &passives {
        wait("passive value", || state.value.get() == 42);
        assert_eq!(client.get_state(), ConnectionState::Connected);
    }
    served.server.stop();
}

/// What the connect and disconnect callbacks of a server did, in order: a
/// connect logs its start and, once its gate lets it, its end.
struct Gated {
    log: Arc<Mutex<Vec<(&'static str, String)>>>,
    /// The connect callback of the client described so waits for it.
    gates: Arc<Mutex<HashMap<String, Arc<crate::event::Event>>>>,
    _handles: [CallbackHandle; 2],
}

impl Gated {
    fn record(server: &StateServer) -> Self {
        let log = Arc::new(Mutex::new(Vec::new()));
        let gates = Arc::new(Mutex::new(
            HashMap::<String, Arc<crate::event::Event>>::new(),
        ));
        let (connects, connect_gates, disconnects) = (log.clone(), gates.clone(), log.clone());
        let handles = [
            server.on_connect(move |client| {
                let name = client.description().to_owned();
                connects.lock().push(("connect", name.clone()));
                let gate = connect_gates.lock().get(&name).cloned();
                if let Some(gate) = gate {
                    gate.wait();
                }
                connects.lock().push(("connected", name));
            }),
            server.on_disconnect(move |client| {
                disconnects
                    .lock()
                    .push(("disconnect", client.description().to_owned()));
            }),
        ];
        Self {
            log,
            gates,
            _handles: handles,
        }
    }

    /// Makes the connect callback of `name` wait for the returned gate.
    fn gate(&self, name: &str) -> Arc<crate::event::Event> {
        let gate = Arc::new(crate::event::Event::new());
        self.gates.lock().insert(name.to_owned(), gate.clone());
        gate
    }

    fn has(&self, event: &str, name: &str) -> bool {
        self.log
            .lock()
            .iter()
            .any(|(logged, client)| *logged == event && client == name)
    }

    fn log(&self) -> Vec<(&'static str, String)> {
        self.log.lock().clone()
    }
}

/// With several callback workers, the disconnect callback of a client
/// starts only once its connect callback has returned, also when a slow
/// connect of another client holds a worker meanwhile.
#[test]
fn every_on_connect_returns_before_the_matching_on_disconnect() {
    if crate::test_support::isolated() {
        return;
    }
    let mut options = ServerOptions::new();
    options.signal_workers = 3;
    let served = serve(options, 2);
    let callbacks = Gated::record(&served.server);

    // One client, gone while its connect callback runs.
    let gate = callbacks.gate("one");
    let (_one, one) = connect(served.port, Role::Passive, "one");
    wait("the connect of one", || callbacks.has("connect", "one"));
    one.disconnect();
    wait("one gone", || served.server.clients().is_empty());
    thread::sleep(Duration::from_millis(200));
    assert!(!callbacks.has("disconnect", "one"), "{:?}", callbacks.log());
    gate.set();
    wait("the disconnect of one", || {
        callbacks.has("disconnect", "one")
    });

    // Two clients: the second comes and goes while the first one's connect
    // callback runs.
    let gate = callbacks.gate("two");
    let (_two, two) = connect(served.port, Role::Passive, "two");
    wait("the connect of two", || callbacks.has("connect", "two"));
    let (_three, three) = connect(served.port, Role::Passive, "three");
    three.disconnect();
    wait("three gone", || served.server.clients().len() == 1);
    thread::sleep(Duration::from_millis(200));
    assert!(
        !callbacks.has("disconnect", "three"),
        "{:?}",
        callbacks.log()
    );
    gate.set();
    two.disconnect();
    wait("the disconnect of two", || {
        callbacks.has("disconnect", "two")
    });

    let log = callbacks.log();
    let order = log
        .iter()
        .map(|(event, name)| (*event, name.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        order,
        [
            ("connect", "one"),
            ("connected", "one"),
            ("disconnect", "one"),
            ("connect", "two"),
            ("connected", "two"),
            ("connect", "three"),
            ("connected", "three"),
            ("disconnect", "three"),
            ("disconnect", "two"),
        ]
    );
    served.server.stop();
}

/// With only passive clients, the server behaves as without a client: no
/// call waits for them, a question finds nobody to ask, and the passive
/// clients still get every change and every take.
#[test]
fn a_server_with_only_passive_clients_is_not_connected() {
    if crate::test_support::isolated() {
        return;
    }
    let served = serve(ServerOptions::new(), 2);
    let (_active, active) = connect(served.port, Role::Active, "operator");
    let (passive, _passive_client) = connect(served.port, Role::Passive, "viewer");
    active.disconnect();
    wait("no active client", || !served.server.is_connected());

    let started = Instant::now();
    served.data.set(&[1, 2, 3], true).unwrap();
    served.take.set(&[4], true, false, true).unwrap();
    served.take.set(&[5], true, false, true).unwrap();
    assert!(started.elapsed() < Duration::from_secs(1), "a call waited");
    assert_eq!(
        served.query.ask(1, Some(Duration::from_secs(5))),
        Err(crate::server::QueryError::NotConnected)
    );
    let sent = served
        .download
        .send_bytes(vec![1, 2], "a.bin", &(), true, None);
    assert!(
        matches!(sent, Err(ServerTransferError::NotConnected)),
        "{sent:?}"
    );

    served.value.set(7).unwrap();
    wait("passive value", || passive.value.get() == 7);
    wait("passive data", || {
        passive.data.get().as_deref() == Some(&[1, 2, 3][..])
    });
    // Takes reach the passive clients through their own queue; nothing
    // waits for a client to take them.
    let mut taken = Vec::new();
    wait("passive takes", || {
        taken.extend(passive.take.take());
        taken.last().is_some_and(|last| last == &[5])
    });
    served.server.stop();
}

/// Stopping the server ends the active and the passive clients with
/// `ServerStopped`, every `on_disconnect` arrives, and a restarted server
/// admits passive clients from an empty list, with no late callback of the
/// old ones.
#[test]
fn stop_ends_every_client_and_a_restart_starts_empty() {
    if crate::test_support::isolated() {
        return;
    }
    let served = serve(ServerOptions::new(), 2);
    let callbacks = Callbacks::record(&served.server);
    // Content every client shows once its first synchronization arrived;
    // the image is the last state a viewer's thread sends. A stop while a
    // viewer's thread is still writing a frame drops its socket, which the
    // client reports as `ConnectionLost`.
    served.value.set(7).unwrap();
    let pixels = [9u8; 4];
    served
        .image
        .set_with_header(
            &pixels,
            [1, 1],
            crate::server::ImageFormat::ColorAlpha,
            &11,
            false,
        )
        .unwrap();
    let clients = [
        connect(served.port, Role::Active, "operator"),
        connect(served.port, Role::Passive, "viewer 1"),
        connect(served.port, Role::Passive, "viewer 2"),
    ];
    for _ in 0..3 {
        assert_eq!(callbacks.next().0, "connect");
    }
    for (state, client) in &clients {
        wait("the first synchronization", || {
            state.value.get() == 7 && state.image.header() == Some(11)
        });
        assert_eq!(client.get_state(), ConnectionState::Connected);
    }
    let started = Instant::now();
    served.server.stop();
    assert!(started.elapsed() < Duration::from_secs(8));
    assert!(served.server.clients().is_empty());
    let mut left = (0..3)
        .map(|_| callbacks.next())
        .map(|(event, client)| {
            assert_eq!(event, "disconnect");
            client.description().to_owned()
        })
        .collect::<Vec<_>>();
    left.sort();
    assert_eq!(left, ["operator", "viewer 1", "viewer 2"]);
    for (_, client) in &clients {
        wait("stopped", || {
            client.get_state() == ConnectionState::Disconnected
        });
        assert_eq!(client.last_reason(), Some(CloseReason::ServerStopped));
    }

    served
        .server
        .start(served.port, Some(Ipv4Addr::LOCALHOST), None)
        .unwrap();
    let (_again, again) = connect(served.port, Role::Passive, "viewer 3");
    assert_eq!(callbacks.next().0, "connect");
    let listed = served.server.clients();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].description(), "viewer 3");
    assert!(callbacks.none_within(Duration::from_millis(300)));
    drop(again);
    served.server.stop();
}

/// `disconnect_client` with a passive client's info closes only it;
/// `disconnect_client(None)` closes only the active one.
#[test]
fn disconnect_client_closes_only_the_one_named() {
    if crate::test_support::isolated() {
        return;
    }
    let served = serve(ServerOptions::new(), 2);
    let (_active, active) = connect(served.port, Role::Active, "operator");
    let (_one, one) = connect(served.port, Role::Passive, "viewer 1");
    let (_two, two) = connect(served.port, Role::Passive, "viewer 2");
    let listed = served.server.clients();
    assert_eq!(listed.len(), 3);
    let viewer = listed
        .iter()
        .find(|client| client.description() == "viewer 1")
        .unwrap();
    served.server.disconnect_client(Some(viewer));
    wait("viewer 1 closed", || {
        one.get_state() == ConnectionState::Disconnected
    });
    assert_eq!(one.last_reason(), Some(CloseReason::ClosedByServer));
    wait("viewer 1 not listed", || served.server.clients().len() == 2);
    assert_eq!(active.get_state(), ConnectionState::Connected);
    assert_eq!(two.get_state(), ConnectionState::Connected);

    served.server.disconnect_client(None);
    wait("active closed", || {
        active.get_state() == ConnectionState::Disconnected
    });
    assert_eq!(active.last_reason(), Some(CloseReason::ClosedByServer));
    thread::sleep(Duration::from_millis(200));
    assert_eq!(two.get_state(), ConnectionState::Connected);
    let listed = served.server.clients();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].description(), "viewer 2");
    served.server.stop();
}

/// `disconnect` and then `connect_as` while an attempt waits for approval
/// change the role: the waiting attempt ends, whether the server approves
/// or refuses it, and the next attempt asks for the new role.
#[test]
fn connect_as_after_disconnect_replaces_an_attempt_waiting_for_approval() {
    if crate::test_support::isolated() {
        return;
    }
    for approve in [true, false] {
        let served = serve(ServerOptions::new(), 1);
        let (asked_sender, asked) = mpsc::channel::<(Role, mpsc::Sender<bool>)>();
        let asked_sender = Mutex::new(asked_sender);
        let _decide = served.server.on_connect_request(move |request| {
            let (answer_sender, answer) = mpsc::channel();
            let _ = asked_sender.lock().send((request.role(), answer_sender));
            answer.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
        });
        let (_state, client) =
            ClientBuilder::<ViewerState>::new(egui::Context::default(), served.port).build();
        client.connect_as(Role::Active);
        let (role, answer) = asked.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(role, Role::Active);
        wait("waiting for approval", || {
            client.get_state() == ConnectionState::WaitingForApproval
        });

        client.disconnect();
        client.connect_as(Role::Passive);
        answer.send(approve).unwrap();
        let (role, answer) = asked
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("no attempt asked for the new role (approve: {approve})"));
        assert_eq!(role, Role::Passive, "approve: {approve}");
        answer.send(true).unwrap();
        wait("connected", || {
            client.get_state() == ConnectionState::Connected
        });
        assert_eq!(client.role(), Role::Passive, "approve: {approve}");
        wait("only the passive client", || {
            served.server.clients().len() == 1 && !served.server.is_connected()
        });
        served.server.stop();
    }
}

/// `disconnect`, `connect_as` and `disconnect` again while an attempt waits
/// for approval end with the client not connected: the `connect_as` is
/// withdrawn, so no second attempt reaches the server.
///
/// The client usually notices the disconnect before the refusal; the unit
/// test `a_final_disconnect_withdraws_a_connect_made_while_an_attempt_ends`
/// in `client.rs` covers both orders.
#[test]
fn a_final_disconnect_withdraws_a_connect_as_during_approval() {
    if crate::test_support::isolated() {
        return;
    }
    let served = serve(ServerOptions::new(), 1);
    let (asked_sender, asked) = mpsc::channel::<(Role, mpsc::Sender<bool>)>();
    let asked_sender = Mutex::new(asked_sender);
    let _decide = served.server.on_connect_request(move |request| {
        let (answer_sender, answer) = mpsc::channel();
        let _ = asked_sender.lock().send((request.role(), answer_sender));
        answer.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
    });
    let (_state, client) =
        ClientBuilder::<ViewerState>::new(egui::Context::default(), served.port).build();
    client.connect_as(Role::Active);
    let (_, answer) = asked.recv_timeout(Duration::from_secs(5)).unwrap();
    wait("waiting for approval", || {
        client.get_state() == ConnectionState::WaitingForApproval
    });

    client.disconnect();
    client.connect_as(Role::Passive);
    client.disconnect();
    answer.send(false).unwrap();
    wait("not connected", || {
        client.get_state() == ConnectionState::NotConnected
    });
    if let Ok((role, answer)) = asked.recv_timeout(Duration::from_millis(500)) {
        let _ = answer.send(false);
        panic!("a withdrawn connect reached the server asking for {role:?}");
    }
    assert_eq!(client.get_state(), ConnectionState::NotConnected);
    assert!(served.server.clients().is_empty());
    served.server.stop();
}

/// A client of one server is never taken for a client of another: their
/// infos differ, and naming one server's client to the other disconnects
/// nobody.
#[test]
fn client_infos_of_two_servers_differ() {
    if crate::test_support::isolated() {
        return;
    }
    let first = serve(ServerOptions::new(), 1);
    let second = serve(ServerOptions::new(), 1);
    let (_one, _one_client) = connect(first.port, Role::Active, "one");
    let (_two, two) = connect(second.port, Role::Active, "two");
    let (one_info, two_info) = (first.server.clients(), second.server.clients());
    assert_ne!(one_info, two_info);
    let infos = std::collections::HashSet::<ClientInfo>::from_iter(
        one_info.iter().chain(&two_info).cloned(),
    );
    assert_eq!(infos.len(), 2);

    second.server.disconnect_client(Some(&one_info[0]));
    thread::sleep(Duration::from_millis(200));
    assert_eq!(two.get_state(), ConnectionState::Connected);
    assert_eq!(second.server.clients(), two_info);
    first.server.stop();
    second.server.stop();
}

/// A client granted the passive role stays passive after its connection
/// ends: it changes nothing locally and its requests and uploads fail.
#[test]
fn a_passive_client_stays_passive_after_its_disconnect() {
    if crate::test_support::isolated() {
        return;
    }
    let served = serve(ServerOptions::new(), 1);
    served.value.set(3).unwrap();
    let (state, client) = connect(served.port, Role::Passive, "viewer");
    wait("value", || state.value.get() == 3);
    let listed = served.server.clients();
    served.server.disconnect_client(Some(&listed[0]));
    wait("disconnected", || {
        client.get_state() == ConnectionState::Disconnected
    });
    assert_eq!(client.role(), Role::Passive);

    state.value.set(9);
    assert_eq!(state.value.get(), 3);
    state.request.send(1);
    assert_eq!(
        state.request.status(),
        RequestStatus::Failed(RequestError::Passive)
    );
    state.upload.send_bytes(vec![1], "a.bin", ());
    assert_eq!(
        state.upload.status(),
        TransferStatus::Failed(TransferError::Passive)
    );
    served.server.stop();
}

/// A passive client over TLS gets the states like a plain one.
#[cfg(feature = "tls")]
#[test]
fn a_passive_client_connects_over_tls() {
    if crate::test_support::isolated() {
        return;
    }
    let mut options = ServerOptions::new();
    options.tls = true;
    let served = serve(options, 1);
    served.value.set(5).unwrap();
    let (state, client) = ClientBuilder::<ViewerState>::new(egui::Context::default(), served.port)
        .tls(crate::Tls::AcceptAny)
        .build();
    client.connect_as(Role::Passive);
    wait("connected", || {
        client.get_state() == ConnectionState::Connected
    });
    assert_eq!(client.role(), Role::Passive);
    wait("value", || state.value.get() == 5);
    served.value.set(6).unwrap();
    wait("change", || state.value.get() == 6);
    served.server.stop();
    wait("stopped", || {
        client.get_state() == ConnectionState::Disconnected
    });
    assert_eq!(client.last_reason(), Some(CloseReason::ServerStopped));
}

/// A passive client that completes its handshake and never reads again:
/// the server's writes to it stay blocked once its socket buffers fill.
fn stalled_passive(port: u16) -> std::net::TcpStream {
    use tokio_tungstenite::tungstenite::{self, Message};
    let stream = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    let (mut socket, _) = tungstenite::client(format!("ws://127.0.0.1:{port}"), stream).unwrap();
    let handshake = crate::protocol::handshake_frame(
        crate::PROTOCOL_VERSION,
        None,
        None,
        Role::Passive,
        "stalled",
    );
    socket.send(Message::Binary(handshake.into())).unwrap();
    socket.into_inner()
}

/// The side of the image stream, its update height and its length.
const SIDE: usize = 256;
const ROWS: usize = 16;
const UPDATES: u64 = 1000;

/// Streams `UPDATES` updates of the image, each sent once the active client
/// acknowledged the one before, and returns how long the active client took
/// to get them all.
fn stream(served: &Served, active: &ViewerState, first: u64) -> Duration {
    let rows = vec![120u8; ROWS * SIDE * 4];
    let start = Instant::now();
    let last = first + UPDATES - 1;
    for header in first..=last {
        let origin = [(header as usize * ROWS) % SIDE, 0];
        served
            .image
            .update_with_header(
                &rows,
                origin,
                [ROWS, SIDE],
                crate::server::ImageFormat::ColorAlpha,
                &header,
                false,
                None,
                false,
            )
            .unwrap();
    }
    wait("the active client's last update", || {
        active.image.header() == Some(last)
    });
    start.elapsed()
}

/// Section 4, tests 6 and 10: a passive client that never reads and one
/// that leaves in the middle of the stream slow neither the active client
/// nor a passive one that keeps up, and the stalled one's entry stays within
/// its bound.
#[test]
fn a_stalled_or_leaving_passive_client_slows_nobody() {
    if crate::test_support::isolated() {
        return;
    }
    let served = serve(ServerOptions::new(), 3);
    let pixels = vec![0u8; SIDE * SIDE * 4];
    served
        .image
        .set_with_header(
            &pixels,
            [SIDE, SIDE],
            crate::server::ImageFormat::ColorAlpha,
            &0,
            false,
        )
        .unwrap();
    let (active, _active_client) = connect(served.port, Role::Active, "operator");
    let (keeping, _keeping_client) = connect(served.port, Role::Passive, "viewer");
    wait("the first image", || active.image.header() == Some(0));

    // The reference: the active client and a passive one that keeps up.
    let mut reference = Vec::new();
    let mut next = 1;
    for _ in 0..3 {
        reference.push(stream(&served, &active, next));
        next += UPDATES;
        let last = next - 1;
        wait("the passive client's update", || {
            keeping.image.header() == Some(last)
        });
    }
    reference.sort();

    let _stalled = stalled_passive(served.port);
    let (_leaving, leaving) = connect(served.port, Role::Passive, "leaving");
    wait("three passive clients", || {
        served.server.clients().len() == 4
    });
    let start = Instant::now();
    let quitter = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        leaving.disconnect();
    });
    let took = stream(&served, &active, next);
    quitter.join().unwrap();
    let last = next + UPDATES - 1;
    wait("the passive client's last update", || {
        keeping.image.header() == Some(last)
    });
    // A blocked write to the stalled client would pause the active stream
    // until the heartbeat or for good, and one to the leaving client until
    // it is gone: seconds. The bound leaves a loaded machine several times
    // the slowest reference run and a second more, so only such a pause
    // exceeds it.
    let bound = reference[2] * 5 + Duration::from_secs(1);
    assert!(
        took <= bound,
        "the stream took {took:?} with a stalled passive, at most {:?} without",
        reference[2]
    );
    assert!(start.elapsed() < Duration::from_secs(10));
    // A base of the image and less than its size queued, plus one unit.
    let counts = served.server.passive_counts().unwrap();
    let state = SIDE * SIDE * 4;
    assert!(
        counts.peak_pending <= 3 * state,
        "a passive client held {} bytes",
        counts.peak_pending
    );
    served.server.stop();
}
