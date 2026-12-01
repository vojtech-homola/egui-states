//! An active client and passive clients of one server, over real sockets.

use std::sync::atomic::{AtomicBool, Ordering};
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

/// A passive client that joins during a burst of changes ends with the
/// server's value and buffer, each `add` applied once; the active client's
/// value never goes back.
#[test]
fn a_passive_client_joins_during_a_burst() {
    if crate::test_support::isolated() {
        return;
    }
    let served = serve(ServerOptions::new(), 1);
    served.data.set(&[], false).unwrap();
    let (active, _active_client) = connect(served.port, Role::Active, "operator");
    let done = Arc::new(AtomicBool::new(false));
    let producer = {
        let (value, data, done) = (served.value.clone(), served.data.clone(), done.clone());
        thread::spawn(move || {
            let mut buffer = Vec::new();
            for i in 0..3000_i32 {
                value.set(i).unwrap();
                data.add(&[i as u8], false).unwrap();
                buffer.push(i as u8);
                if i % 100 == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            done.store(true, Ordering::Release);
            buffer
        })
    };
    let watcher = {
        let (value, done) = (active.value.clone(), done.clone());
        thread::spawn(move || {
            let mut last = 0;
            while !done.load(Ordering::Acquire) || value.get() != 2999 {
                let seen = value.get();
                assert!(seen >= last, "the active client went from {last} to {seen}");
                last = seen;
                thread::yield_now();
            }
        })
    };
    thread::sleep(Duration::from_millis(5));
    let (passive, _passive_client) = connect(served.port, Role::Passive, "viewer");
    let buffer = producer.join().unwrap();
    watcher.join().unwrap();
    wait("the passive value", || passive.value.get() == 2999);
    wait("the passive buffer", || {
        passive.data.get().as_deref() == Some(&buffer[..])
    });
    wait("the active buffer", || {
        active.data.get().as_deref() == Some(&buffer[..])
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
    let mut events = [callbacks.next(), callbacks.next()];
    events.sort_by_key(|(event, _)| *event);
    assert_eq!(events[0].1.description(), "second");
    assert_eq!(events[1].1.description(), "first");
    assert!(callbacks.none_within(Duration::from_millis(300)));

    served.value.set(42).unwrap();
    for (state, client) in &passives {
        wait("passive value", || state.value.get() == 42);
        assert_eq!(client.get_state(), ConnectionState::Connected);
    }
    served.server.stop();
}

/// With only passive clients, the server behaves as without a client: no
/// call waits for them, a question finds nobody to ask, and the passive
/// clients still get every change.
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
    // Takes not cached are not kept for anyone.
    assert_eq!(passive.take.take(), None);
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
    let clients = [
        connect(served.port, Role::Active, "operator"),
        connect(served.port, Role::Passive, "viewer 1"),
        connect(served.port, Role::Passive, "viewer 2"),
    ];
    for _ in 0..3 {
        assert_eq!(callbacks.next().0, "connect");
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
