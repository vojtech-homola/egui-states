//! Identical client assertions for the generated Python and Rust servers.
use egui_states::{
    Client, ClientBuilder, CloseReason, ConnectionState, Reconnect, RequestError, RequestStatus,
    Role,
};
use egui_states_test_schema::{State, integration::IntegrationState};
use std::time::{Duration, Instant};

pub use crate::scenario_registry::SCENARIOS;

pub fn wait<T>(label: &str, condition: impl FnMut() -> Option<T>) -> T {
    wait_within(label, Duration::from_secs(5), condition)
}

/// Like [`wait`], with its own `timeout`.
pub fn wait_within<T>(
    label: &str,
    timeout: Duration,
    mut condition: impl FnMut() -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = condition() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out: {label}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The description of every client of the run, set once by `client-probe`.
static DESCRIPTION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Describes every client of the run with `description`.
pub fn set_description(description: String) {
    DESCRIPTION
        .set(description)
        .expect("the description was set twice");
}

/// The description of the run's clients; empty unless one was set.
fn description() -> String {
    DESCRIPTION.get().cloned().unwrap_or_default()
}

/// The role the clients of the run ask for, set once by `client-probe`.
static ROLE: std::sync::OnceLock<Role> = std::sync::OnceLock::new();

/// Makes every client of the run ask for `role`.
pub fn set_role(role: Role) {
    ROLE.set(role).expect("the role was set twice");
}

/// The role the run's clients ask for; active unless one was set.
fn role() -> Role {
    ROLE.get().copied().unwrap_or(Role::Active)
}

pub struct Connection(pub Client);
impl Drop for Connection {
    fn drop(&mut self) {
        self.0.disconnect();
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.0.get_state() == ConnectionState::Connected && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn connect(port: u16) -> (State, Connection) {
    connect_client(builder(port))
}

/// A client builder of the run, with its description.
fn builder(port: u16) -> ClientBuilder<State> {
    ClientBuilder::<State>::new(egui::Context::default(), port).description(description())
}

/// Connects a client from `builder`, using the layout hash as its version.
fn connect_client(builder: ClientBuilder<State>) -> (State, Connection) {
    let hash = builder.get_version_hash();
    let (state, client) = builder.version(hash).build();
    let connection = Connection(client);
    wait("client connection", || {
        connection.0.connect();
        (connection.0.get_state() == ConnectionState::Connected).then_some(())
    });
    wait("initial synchronized value", || {
        (state.integration.value.get() == 7).then_some(())
    });
    (state, connection)
}

/// Connects a client to a server that runs no scenario, so its states keep
/// their initial values.
fn connect_unconfigured(port: u16) -> (State, Connection) {
    let builder = builder(port);
    let hash = builder.get_version_hash();
    let (state, client) = builder.version(hash).build();
    let connection = Connection(client);
    wait("client connection", || {
        connection.0.connect_as(role());
        (connection.0.get_state() == ConnectionState::Connected).then_some(())
    });
    (state, connection)
}

fn once<T: PartialEq + std::fmt::Debug>(
    label: &str,
    expected: T,
    mut take: impl FnMut() -> Option<T>,
) {
    assert_eq!(wait(label, &mut take), expected, "{label}");
    assert_eq!(take(), None, "{label} consumed more than once");
}

fn phase(s: &IntegrationState, n: u32) {
    wait(&format!("server phase {n}"), || {
        (s.phase.get() == n).then_some(())
    });
}

/// How long the client waits for a server command that runs file transfers:
/// longer than the servers wait for their transfers (10 s), so a stalled
/// transfer fails on the server, with the server's error.
const TRANSFER_PHASE_TIMEOUT: Duration = Duration::from_secs(15);

/// Like [`phase`], for a command that runs file transfers.
fn transfer_phase(s: &IntegrationState, n: u32) {
    let label = format!("server phase {n}");
    wait_within(&label, TRANSFER_PHASE_TIMEOUT, || {
        (s.phase.get() == n).then_some(())
    });
}

/// Waits until the server has handled every earlier command and the client
/// has everything the server sent for them.
///
/// It takes two commands: after a reconnect the phase can still hold 99 from
/// an earlier barrier, so waiting for 99 alone would not wait for anything.
fn barrier(s: &IntegrationState) {
    s.command.emit(98u32);
    phase(s, 98);
    s.command.emit(99u32);
    phase(s, 99);
}

pub fn run(port: u16, scenario: &str) {
    match scenario {
        "images-wire" => return images_wire(port),
        "takeover" => return takeover(port),
        "rejected-client" => return rejected_client(port),
        "busy-client" => return busy_client(port),
        "client-roles" => return client_roles(port),
        "passive-clients" => return passive_clients(port),
        "passive-policy" => return passive_policy(port),
        "connect-request" => return connect_request(port),
        _ => {}
    }
    let (state, connection) = connect(port);
    let s = &state.integration;
    match scenario {
        "sync" => {
            wait("initial collection", || {
                s.items.read(|v| (v == &[1, 2]).then_some(()))
            });
            s.command.emit(1u32);
            wait("server update", || (s.value.get() == 21).then_some(()));
            s.value.set_signal(42);
            wait("value callback", || {
                (s.callback_value.get() == 42).then_some(())
            });
            s.command.emit(2u32);
            wait("collection callback", || {
                s.items.read(|v| (v == &[1, 2, 42]).then_some(()))
            });
            wait("map callback", || {
                s.map.read(|v| (v.get(&9) == Some(&900)).then_some(()))
            });
        }
        "takes" => {
            s.command.emit(3u32);
            once("float take", vec![-1.25, 0.0, 2.5], || {
                state.data_take.take_samples.take()
            });
            once("sparse float take", vec![9.5, -2.25], || {
                state.data_multi_take.samples.take(513)
            });
            once("nested take", vec![0, u16::MAX], || {
                state.data_multi_take.nested.buffer.take(24)
            });
            once("value payload", String::from("payload"), || s.take.take());
            once("unit payload", (), || s.empty.take());
            once("data payload", vec![0, 1, 255], || s.data.take());
            once("sparse multi payload", vec![100, 200], || s.multi.take(7));
            once("empty sparse payload", Vec::<u16>::new(), || {
                s.multi.take(42)
            });
            assert!(s.multi.take(0).is_none());
            s.command.emit(4u32);
            once("empty string", String::new(), || s.take.take());
            once("empty data", Vec::<u8>::new(), || s.data.take());
            barrier(s);
            assert!(s.take.take().is_none());
            assert!(s.empty.take().is_none());
            assert!(s.data.take().is_none());
            assert!(s.multi.take(7).is_none());
            assert!(s.multi.take(42).is_none());
            drop(connection);
            let (next, _connection) = connect(port);
            barrier(&next.integration);
            assert!(next.integration.take.take().is_none());
            assert!(next.integration.empty.take().is_none());
            assert!(next.integration.data.take().is_none());
            assert!(next.integration.multi.take(7).is_none());
            assert!(next.data_take.take_samples.take().is_none());
            assert!(next.data_multi_take.nested.buffer.take(24).is_none());
        }
        "blocking-value" | "blocking-empty" | "blocking-data" | "blocking-multi" => {
            let command: u32 = match scenario {
                "blocking-value" => 10,
                "blocking-empty" => 11,
                "blocking-data" => 12,
                _ => 13,
            };
            s.command.emit(command);
            phase(s, 1);
            // A negative assertion over a bounded interval proves the subsequent
            // send remains pending while the first payload is unconsumed.
            let until = Instant::now() + Duration::from_millis(150);
            while Instant::now() < until {
                assert_eq!(s.phase.get(), 1, "send completed before consumption");
                std::thread::sleep(Duration::from_millis(5));
            }
            match command {
                10 => assert_eq!(wait("first value", || s.take.take()), "first"),
                11 => {
                    wait("first unit", || s.empty.take());
                }
                12 => assert_eq!(wait("first data", || s.data.take()), vec![1, 2]),
                _ => assert_eq!(wait("first multi", || s.multi.take(73)), vec![100, 200]),
            }
            phase(s, 2);
            match command {
                10 => once("second value", String::new(), || s.take.take()),
                11 => once("second unit", (), || s.empty.take()),
                12 => once("second data", Vec::<u8>::new(), || s.data.take()),
                _ => once("second multi", Vec::<u16>::new(), || s.multi.take(73)),
            }
            barrier(s);
        }
        "cache" => {
            once("cached data", vec![8, 9], || s.cached.take());
            once("cached sparse data", vec![500, 600], || {
                s.cached_multi.take(91)
            });
            drop(connection);
            let (next, _connection) = connect(port);
            once("cached data for new client", vec![8, 9], || {
                next.integration.cached.take()
            });
            once("cached sparse data for new client", vec![500, 600], || {
                next.integration.cached_multi.take(91)
            });
        }
        "wire" => {
            use egui_states_test_schema::sections::{TestEnum2, TestStruct2, WirePacket};
            let expected = WirePacket {
                signed: i64::MIN,
                unsigned: u64::MAX,
                text: "žluťoučký 🦀".into(),
                optional: Some(i32::MIN),
                fixed: [0, 32768, u16::MAX],
                nested: TestStruct2 {
                    enabled: true,
                    level: u16::MAX,
                    name: "中".into(),
                },
                choice: TestEnum2::Z,
            };
            wait("non-default packet synchronization", || {
                (s.wire.get() == expected).then_some(())
            });
            for (text, optional, choice) in [
                ("", None, TestEnum2::X),
                ("λ🦀", Some(i32::MAX), TestEnum2::Y),
            ] {
                let packet = WirePacket {
                    signed: i64::MAX,
                    unsigned: 0,
                    text: text.into(),
                    optional,
                    fixed: [u16::MAX, 0, 1],
                    nested: TestStruct2 {
                        enabled: false,
                        level: 0,
                        name: "".into(),
                    },
                    choice,
                };
                s.wire.set_signal(packet.clone());
                wait("server decoded and echoed complete packet", || {
                    (s.wire_echo.get() == packet).then_some(())
                });
            }
        }
        "take-controls" => {
            s.command.emit(22u32);
            phase(s, 22);
            assert!(
                s.multi.take(7).is_none(),
                "removed payload remains consumable"
            );
            once("unrelated sparse key survives removal", vec![9], || {
                s.multi.take(900)
            });
            s.command.emit(22u32);
            barrier(s);
            s.command.emit(23u32);
            phase(s, 23);
            assert!(
                s.multi.take(900).is_none(),
                "reset payload remains consumable"
            );
            s.command.emit(22u32);
            phase(s, 22);
            once("progress after reset", vec![9], || s.multi.take(900));
        }
        "cache-replacement" => {
            s.command.emit(20u32);
            phase(s, 20);
            drop(connection);
            let (next, next_connection) = connect(port);
            let s = &next.integration;
            barrier(s);
            once("replacement cache", vec![31, 32], || s.cached.take());
            once("replacement sparse cache", vec![17], || {
                s.cached_multi.take(513)
            });
            assert!(s.cached_multi.take(91).is_none());
            s.command.emit(21u32);
            phase(s, 21);
            once("uncached payload", vec![41], || s.cached.take());
            drop(next_connection);
            let (last, _last_connection) = connect(port);
            barrier(&last.integration);
            assert!(
                last.integration.cached.take().is_none(),
                "uncached send must clear old cache"
            );
            assert!(last.integration.cached_multi.take(513).is_none());
        }
        "blocking-remove" | "blocking-reset" => {
            s.command.emit(if scenario == "blocking-remove" {
                24u32
            } else {
                25u32
            });
            // The discard acknowledges key 7, so the server may already be past 24.
            wait("server phase 24 or 25", || {
                matches!(s.phase.get(), 24 | 25).then_some(())
            });
            assert!(s.multi.take(7).is_none());
            wait(
                "next key progresses after discarding pending blocking payload",
                || (s.phase.get() == 25).then_some(()),
            );
            once("next key", vec![9], || s.multi.take(513));
        }
        "disconnect-pending" => {
            s.command.emit(12u32);
            phase(s, 1);
            drop(connection);
            // The second blocking send must release on disconnect without replay.
            let (next, _connection) = connect(port);
            barrier(&next.integration);
            assert!(next.integration.data.take().is_none());
        }
        "values-wire" => values_wire(&state),
        "collections-wire" => collections_wire(&state),
        "numeric-wire" => numeric_wire(&state),
        "data-headers" => data_headers(port, &state, connection),
        "image-headers" => image_headers(port, &state, connection),
        "data-enums" => data_enums(&state),
        "file-transfers" => file_transfers(&state),
        "uploads" => uploads(&state),
        "requests" => requests(port, &state, connection),
        "queries" => queries(port, &state, connection),
        _ => panic!("unknown scenario: {scenario}"),
    }
}

/// Waits until `status` returns a failure, and returns its error.
fn failed(label: &str, mut status: impl FnMut() -> RequestStatus) -> RequestError {
    wait(label, || match status() {
        RequestStatus::Failed(error) => Some(error),
        _ => None,
    })
}

/// Every outcome of a request, a cancel followed by an immediate send, and a
/// disconnect while a request is pending.
fn requests(port: u16, state: &State, connection: Connection) {
    let s = &state.integration;

    // An answer, taken once.
    assert!(s.echo.send("hi"));
    once("echo answer", String::from("echo hi"), || s.echo.take());
    assert_eq!(s.echo.status(), RequestStatus::Idle);
    assert!(s.ping.send(()));
    once("unit answer", (), || s.ping.take());

    // A rejection, a handler error and a missing handler.
    s.reject.send("not allowed");
    assert_eq!(
        failed("rejection", || s.reject.status()),
        RequestError::Rejected("not allowed".into())
    );
    s.fail.send(3u32);
    match failed("handler error", || s.fail.status()) {
        RequestError::Handler(message) => assert!(message.contains("bad 3"), "{message}"),
        error => panic!("expected a handler error, got {error:?}"),
    }
    s.missing.send(1u8);
    assert_eq!(
        failed("missing handler", || s.missing.status()),
        RequestError::NoHandler
    );
    // An error stays until the next send.
    assert!(s.reject.take().is_none());
    assert!(matches!(s.reject.status(), RequestStatus::Failed(_)));

    // An answer that cannot be sent: too large, or in Python for 0 not a
    // string.
    for number in [1u32, 0] {
        s.unsendable.send(number);
        match failed("unsendable answer", || s.unsendable.status()) {
            RequestError::Handler(message) => assert!(
                message.starts_with("the answer could not be sent: "),
                "{message}"
            ),
            error => panic!("expected a handler error, got {error:?}"),
        }
    }

    // What the handler changed before it returned is there with the answer.
    for number in [5, -6] {
        s.ordered.send(number);
        wait("ordered answer", || s.ordered.take());
        assert_eq!(s.request_value.get(), number);
    }

    // A cancel and an immediate send: only the second answer arrives.
    s.command.emit(50u32);
    phase(s, 50);
    s.slow.send(1u32);
    wait("first slow request started", || {
        (s.request_started.get() == 1).then_some(())
    });
    // The closed gate holds the answer, so the request is still pending.
    assert!(s.slow.is_busy());
    assert!(!s.slow.is_free());
    s.slow.cancel();
    assert_eq!(s.slow.status(), RequestStatus::Idle);
    assert!(s.slow.send(2u32));
    s.command.emit(51u32);
    phase(s, 51);
    once("second slow answer", 2, || s.slow.take());
    barrier(s);
    assert_eq!(s.slow.status(), RequestStatus::Idle);

    // A disconnect fails a pending request, and its answer reaches no
    // later connection.
    s.command.emit(50u32);
    phase(s, 50);
    s.slow.send(3u32);
    wait("third slow request started", || {
        (s.request_started.get() == 3).then_some(())
    });
    drop(connection);
    assert_eq!(
        failed("disconnected request", || s.slow.status()),
        RequestError::Disconnected
    );
    let (next, _connection) = connect(port);
    let n = &next.integration;
    // The new client waits with the number of the old request, 3, while that
    // handler still runs, so it would take the old answer for its own if the
    // server did not drop it. Its cancelled requests are replaced while they
    // wait.
    for number in [10u32, 11] {
        assert!(n.slow.send(number));
        n.slow.cancel();
    }
    assert!(n.slow.send(4u32));
    n.command.emit(51u32);
    phase(n, 51);
    once("slow answer on the new connection", 4, || n.slow.take());
    barrier(n);
    assert_eq!(n.slow.status(), RequestStatus::Idle);
    assert_eq!(
        s.slow.status(),
        RequestStatus::Failed(RequestError::Disconnected)
    );
    // Without a connection a send fails at once.
    assert!(s.slow.send(9u32));
    assert_eq!(
        s.slow.status(),
        RequestStatus::Failed(RequestError::NotConnected)
    );
}

/// Waits until the server wrote `expected` to `query_result`.
fn query_result(s: &IntegrationState, label: &str, expected: &str) {
    wait(label, || (s.query_result.get() == expected).then_some(()));
}

/// Every way a question of the server ends: answered, queued, timed out,
/// cancelled, refused for capacity, ended by a disconnect, and asked inside
/// a callback.
fn queries(port: u16, state: &State, connection: Connection) {
    let s = &state.integration;

    // What the server changed before it asked is there with the question.
    s.command.emit(60u32);
    wait("question q1", || s.question.is_pending().then_some(()));
    assert_eq!(s.query_marker.get(), 7);
    assert_eq!(s.question.get().as_deref(), Some("q1"));
    assert!(s.question.answer("a1"));
    assert!(!s.question.is_pending());
    query_result(s, "answer to q1", "a1");

    // Three sends take their turns in order.
    s.command.emit(61u32);
    for notice in ["n1", "n2", "n3"] {
        let shown = wait(&format!("notice {notice}"), || s.question.get());
        assert_eq!(shown, notice);
        assert!(s.question.answer("seen"));
    }
    query_result(s, "the queue drained", "not busy");

    // A timeout withdraws the question; a late answer is refused.
    s.command.emit(62u32);
    wait("timed question", || s.question.get());
    wait("timed question withdrawn", || {
        (!s.question.is_pending()).then_some(())
    });
    assert!(!s.question.answer("late"));
    query_result(s, "timeout", "Timeout");

    // A cancel withdraws it as well.
    s.command.emit(63u32);
    wait("question to cancel", || s.question.get());
    s.command.emit(64u32);
    wait("cancelled question withdrawn", || {
        (!s.question.is_pending()).then_some(())
    });
    query_result(s, "cancel", "Cancelled");

    // The capacity of one refuses a second send while the first is shown.
    s.command.emit(65u32);
    query_result(s, "two sends", "[true, false]");
    assert_eq!(wait("confirm", || s.confirm.get()), ());
    assert!(s.confirm.answer(true));

    // A disconnect ends the question, and the next client never sees it.
    s.command.emit(66u32);
    wait("question to disconnect", || s.question.get());
    drop(connection);
    wait("question dropped", || {
        (!s.question.is_pending()).then_some(())
    });
    let (next, _connection) = connect(port);
    let n = &next.integration;
    query_result(n, "disconnect", "Disconnected");
    barrier(n);
    assert!(!n.question.is_pending());

    // A question asked inside a callback is answered.
    n.command.emit(67u32);
    assert_eq!(
        wait("question in a callback", || n.question.get()).as_str(),
        "in callback"
    );
    assert!(n.question.answer("from the UI"));
    query_result(n, "answer in a callback", "from the UI");
    barrier(n);
}

/// Waits up to 10 s for `condition`; exits the probe with 1 when it does not
/// come.
fn hold_until(label: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        if Instant::now() >= deadline {
            eprintln!("client-probe: {label} did not happen within 10 s");
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `client-probe connect-once PORT`: makes one connection attempt in the
/// run's role and prints `connected ROLE` with the granted role, or
/// `refused REASON` with the reason the attempt ended.
pub fn connect_once(port: u16) {
    use std::io::Write as _;

    let (_state, client) = builder(port).build();
    client.connect_as(role());
    let state = wait("the end of the attempt", || {
        let state = client.get_state();
        let ended = !matches!(
            state,
            ConnectionState::NotConnected
                | ConnectionState::Connecting
                | ConnectionState::WaitingForApproval
        );
        ended.then_some(state)
    });
    match state {
        ConnectionState::Connected => println!("connected {:?}", client.role()),
        _ => println!("refused {:?}", client.last_reason()),
    }
    std::io::stdout().flush().unwrap();
    client.disconnect();
}

/// A state tree without any of the server's states.
struct Unknown;

impl egui_states::State for Unknown {
    const NAME: &'static str = "Unknown";

    fn new(_: &mut impl egui_states::StatesCreator) -> Self {
        Self
    }
}

/// `client-probe report PORT`: connects in the run's role with a client that
/// knows none of the server's states, so it reports each state of the
/// server's synchronization to the server as an error, as a client of
/// another layout would. Prints `reported` once connected, and stays a
/// moment so the reports go out.
pub fn report(port: u16) {
    use std::io::Write as _;

    let (_state, client) = ClientBuilder::<Unknown>::new(egui::Context::default(), port)
        .description(description())
        .build();
    let connection = Connection(client);
    connection.0.connect_as(role());
    wait("client connection", || {
        (connection.0.get_state() == ConnectionState::Connected).then_some(())
    });
    println!("reported");
    std::io::stdout().flush().unwrap();
    std::thread::sleep(Duration::from_millis(500));
}

/// `client-probe hold-query PORT`: shows the next question of `question`
/// without answering it and prints `holding` once it is pending. It returns
/// once another question is shown, which the server sends only after it
/// withdrew the held one: the turn was freed.
pub fn hold_query(port: u16) {
    use std::io::Write as _;

    let (state, _connection) = connect_unconfigured(port);
    let question = &state.integration.question;
    let mut held = None;
    hold_until("a question", || {
        held = question.get();
        held.is_some()
    });
    println!("holding");
    std::io::stdout().flush().unwrap();
    hold_until("the next question", || {
        let shown = question.get();
        shown.is_some() && shown != held
    });
}

/// `client-probe answer-notice PORT`: answers the next question of `notice`
/// with `()`.
pub fn answer_notice(port: u16) {
    let (state, _connection) = connect_unconfigured(port);
    let notice = &state.integration.notice;
    hold_until("a notice", || notice.get().is_some());
    assert!(notice.answer(()));
    // The answer is sent before the connection closes.
    std::thread::sleep(Duration::from_millis(200));
}

/// Typed image headers arrive with their images, stay or change with
/// updates and alone, and come again with the images to a new client.
fn image_headers(port: u16, state: &State, connection: Connection) {
    let s = &state.integration;
    let i = &state.image;
    assert_eq!(i.framed.header(), None);
    s.command.emit(37u32);
    phase(s, 37);
    let framed = meta(3.0, "frame 3", &[2]);
    let (_, size, header) = i.framed.get_with_header().expect("framed is set");
    assert_eq!((size, header), ([1, 2], framed.clone()));
    assert_eq!(i.framed_keys.header(4), Some(meta(4.0, "key 4", &[])));
    let renamed = meta(5.5, "key 5 renamed", &[]);
    assert_eq!(i.framed_keys.header(5), Some(renamed.clone()));

    drop(connection);
    let (next, _connection) = connect(port);
    let i = &next.image;
    // The two states arrive one after the other, so both are waited for.
    wait("stored image headers for a new client", || {
        (i.framed.header() == Some(framed.clone())
            && i.framed_keys.header(5) == Some(renamed.clone()))
        .then_some(())
    });
}

/// Every variant shape of the enum with data, as the servers' `all_commands`.
fn all_commands() -> Vec<egui_states_test_schema::data_enums::TestCommand> {
    use egui_states_test_schema::data_enums::{TestCommand, TestStatus};
    use egui_states_test_schema::sections::{TestEnum, TestStruct2};
    vec![
        TestCommand::Stop,
        TestCommand::MoveTo { x: 1.5, y: -2.5 },
        TestCommand::SetGain(0.25),
        TestCommand::Pair(-3, "pair".into()),
        TestCommand::Choose(TestEnum::C),
        TestCommand::Load {
            path: "a.tif".into(),
            summary: Some(TestStruct2 {
                enabled: true,
                level: 7,
                name: "seven".into(),
            }),
        },
        TestCommand::Report(TestStatus::Busy { progress: 0.5 }),
        TestCommand::None,
        TestCommand::Keyword { from: 255 },
    ]
}

/// Waits for an offer on `download` and reads it.
fn offered<M: egui_states::TransferMeta, R>(
    download: &egui_states::Download<M>,
    f: impl FnOnce(&egui_states::DownloadOffer<M>) -> R,
) -> R {
    wait("offer", || {
        (download.status() == egui_states::TransferStatus::Offered).then_some(())
    });
    download.read_offer(f).expect("the offer waits")
}

/// Waits until the transfer of `download` has ended and returns how.
fn downloaded<M: egui_states::TransferMeta>(
    download: &egui_states::Download<M>,
) -> egui_states::TransferStatus {
    wait("download", || {
        (!download.is_busy()).then(|| download.status())
    })
}

/// Waits until a send of `upload` has ended and returns how.
fn uploaded<M: egui_states::TransferMeta>(
    upload: &egui_states::Upload<M>,
) -> egui_states::TransferStatus {
    wait("upload", || (!upload.is_busy()).then(|| upload.status()))
}

/// Enums with data in every state kind, header and transfer: the servers
/// set them on command 38 and check what the client sent on command 39.
fn data_enums(state: &State) {
    use egui_states::TransferStatus;
    use egui_states_test_schema::data_enums::{TestCommand, TestJob, TestStatus};
    use egui_states_test_schema::sections::TestEnum;
    use std::collections::HashMap;

    let s = &state.integration;
    let e = &state.data_enums;
    // The initial values of the definition, synchronized from the server.
    assert_eq!(e.command.get(), TestCommand::MoveTo { x: 1.5, y: -2.0 });
    assert_eq!(e.fixed.get(), TestCommand::SetGain(0.5));
    assert_eq!(
        e.job.get(),
        TestJob {
            name: "job".into(),
            status: TestStatus::Busy { progress: 0.25 }
        }
    );
    assert_eq!(e.optional.get(), Some(TestStatus::Failed("init".into())));

    s.command.emit(38u32);
    let meta = offered(&e.download, |offer| offer.meta().clone());
    assert_eq!(
        meta,
        TestCommand::Report(TestStatus::Busy { progress: 1.0 })
    );
    assert!(e.download.accept_memory(1024));
    phase(s, 38);
    assert_eq!(downloaded(&e.download), TransferStatus::Done);
    assert_eq!(e.download.take_data().unwrap(), b"enum");
    assert_eq!(e.command.get(), TestCommand::Pair(-1, "server".into()));
    assert_eq!(
        e.fixed.get(),
        TestCommand::Report(TestStatus::Failed("fixed".into()))
    );
    assert_eq!(
        e.job.get(),
        TestJob {
            name: "server".into(),
            status: TestStatus::Idle
        }
    );
    assert_eq!(e.optional.get(), None);
    e.list.read(|list| assert_eq!(list, &all_commands()));
    e.table.read(|table| {
        assert_eq!(
            table,
            &HashMap::from([(1, TestStatus::Busy { progress: 0.75 })])
        )
    });
    let load = TestCommand::Load {
        path: "data.bin".into(),
        summary: None,
    };
    assert_eq!(e.data.get_with_header(), Some((vec![1, 2], load)));
    assert_eq!(
        e.data_multi.header(3),
        Some(TestCommand::Choose(TestEnum::B))
    );
    assert_eq!(
        e.image.header(),
        Some(TestCommand::MoveTo { x: 0.5, y: 1.5 })
    );
    assert_eq!(e.images.header(2), Some(TestCommand::None));
    once("take", TestCommand::Keyword { from: 9 }, || e.take.take());
    once("data take", (vec![5], TestCommand::Stop), || {
        e.data_take.take_with_header()
    });
    once(
        "keyed data take",
        (vec![6], TestCommand::SetGain(6.0)),
        || e.data_multi_take.take_with_header(6),
    );

    e.command.set(TestCommand::Load {
        path: "client".into(),
        summary: None,
    });
    e.optional.set(Some(TestStatus::Busy { progress: 0.125 }));
    for command in all_commands() {
        e.commands.emit(command);
    }
    assert!(
        e.upload
            .send_bytes(b"up".to_vec(), "up.bin", TestCommand::Pair(2, "up".into()))
    );
    assert_eq!(uploaded(&e.upload), TransferStatus::Done);
    s.command.emit(39u32);
    phase(s, 39);
}

/// Downloads in memory, with metadata, rejected, and as a folder of files;
/// the servers send on commands 40 to 42 and check their finished callbacks
/// on command 43.
fn file_transfers(state: &State) {
    use egui_states::TransferStatus;
    use egui_states_test_schema::transfers::TransferInfo;

    let s = &state.integration;
    let t = &state.transfers;
    s.command.emit(40u32);
    let plain = offered(&t.files, |offer| {
        (offer.name().to_string(), offer.total_size())
    });
    assert_eq!(plain, ("hello.txt".to_string(), Some(5)));
    assert!(t.files.accept_memory(1024));
    let typed = offered(&t.results, |offer| offer.meta().clone());
    assert_eq!(
        typed,
        TransferInfo {
            run: 42,
            label: "label".into()
        }
    );
    assert!(t.results.accept_memory(1024));
    transfer_phase(s, 40);
    assert_eq!(downloaded(&t.files), TransferStatus::Done);
    assert_eq!(t.files.take_data().unwrap(), b"hello");
    assert_eq!(downloaded(&t.results), TransferStatus::Done);
    assert_eq!(t.results.take_data().unwrap(), b"meta");

    s.command.emit(41u32);
    offered(&t.files, |_| ());
    assert!(t.files.reject("nope"));
    assert_eq!(t.files.status(), TransferStatus::Idle);
    transfer_phase(s, 41);

    s.command.emit(42u32);
    let mut names = offered(&t.files, |offer| {
        offer
            .files()
            .iter()
            .map(|f| f.name().to_string())
            .collect::<Vec<_>>()
    });
    names.sort();
    assert_eq!(names, ["run/a.txt", "run/empty", "run/sub/b.txt"]);
    let dir = std::env::temp_dir().join(format!("egui_states_probe_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(t.files.accept_dir(&dir));
    transfer_phase(s, 42);
    assert_eq!(downloaded(&t.files), TransferStatus::Done);
    assert_eq!(std::fs::read(dir.join("run/a.txt")).unwrap(), b"alpha");
    assert_eq!(std::fs::read(dir.join("run/sub/b.txt")).unwrap(), b"beta");
    assert_eq!(std::fs::read(dir.join("run/empty")).unwrap(), b"");
    let _ = std::fs::remove_dir_all(&dir);

    s.command.emit(43u32);
    transfer_phase(s, 43);
}

/// Uploads: the servers accept the typed endpoint's offers into memory, fail
/// or answer otherwise for the labels below, and have no receiver on the
/// other endpoint; they check the uploads on command 44.
fn uploads(state: &State) {
    use egui_states::{TransferError, TransferStatus};
    use egui_states_test_schema::transfers::TransferInfo;

    let s = &state.integration;
    let t = &state.transfers;
    let info = TransferInfo {
        run: 7,
        label: "up".into(),
    };
    assert!(t.inputs.send_bytes(b"upload".to_vec(), "u.bin", info));
    assert_eq!(uploaded(&t.inputs), TransferStatus::Done);
    let failing = TransferInfo {
        run: 13,
        label: "fail".into(),
    };
    assert!(t.inputs.send_bytes(b"bad".to_vec(), "bad.bin", failing));
    let status = uploaded(&t.inputs);
    assert!(
        matches!(
            &status,
            TransferStatus::Failed(TransferError::Receiver(message))
                if message.contains("the test receiver refuses run 13")
        ),
        "{status:?}"
    );
    let send = |label: &str| {
        let info = TransferInfo {
            run: 14,
            label: label.into(),
        };
        assert!(t.inputs.send_bytes(b"late".to_vec(), "late.bin", info));
        uploaded(&t.inputs)
    };
    // A receiver that answers and then fails keeps its answer.
    assert_eq!(send("accept-then-fail"), TransferStatus::Done);
    assert_eq!(
        send("reject-then-fail"),
        TransferStatus::Failed(TransferError::Rejected("refused first".into()))
    );
    assert_eq!(
        send("unanswered"),
        TransferStatus::Failed(TransferError::Rejected("the offer was not answered".into()))
    );
    // A message that is not valid Unicode on a Python server still arrives,
    // with a replacement character.
    let status = send("surrogate");
    assert!(
        matches!(
            &status,
            TransferStatus::Failed(TransferError::Receiver(message)) if message.contains('\u{fffd}')
        ),
        "{status:?}"
    );
    // A long message arrives cut.
    let status = send("long");
    assert!(
        matches!(
            &status,
            TransferStatus::Failed(TransferError::Receiver(message))
                if message.len() <= 4096 && message.contains("xxxx") && message.ends_with('…')
        ),
        "{status:?}"
    );
    assert!(t.logs.send_bytes(b"log".to_vec(), "log.txt", ()));
    assert_eq!(
        uploaded(&t.logs),
        TransferStatus::Failed(TransferError::NoReceiver)
    );
    s.command.emit(44u32);
    phase(s, 44);
}

/// Every value shape crosses the wire in both directions. The servers set the
/// values on command 30 and compare the client's values on command 31.
fn values_wire(state: &State) {
    use egui_states_test_schema::sections::{TestEnum, TestEnum2, TestStruct, TestStruct2};
    use std::collections::HashMap;

    let s = &state.integration;
    let (v, c, st, w) = (
        &state.values,
        &state.custom_values,
        &state.statics,
        &state.wire_types,
    );
    s.command.emit(30u32);
    phase(s, 30);
    assert!(v.bool_value.get());
    assert_eq!(v.count.get(), -123_456);
    assert_eq!(v.ratio.get(), 0.375);
    assert_eq!(v.queued_progress.get(), 0.625);
    assert_eq!(v.title.get(), "ünïcødé 🦀");
    assert_eq!(v.optional_value.get(), Some(-5));
    assert_eq!(v.fixed_numbers.get(), [1, 65535, 0]);
    assert_eq!(v.test_enum.get(), TestEnum::C);
    assert_eq!(v.nested.secondary_choice.get(), TestEnum2::X);
    assert_eq!(v.nested.selected_enum.get(), Some(TestEnum::B));
    assert_eq!(
        c.point.get(),
        TestStruct {
            x: -1.5,
            y: 2.25,
            label: "point".into()
        }
    );
    assert_eq!(
        c.optional_struct.get(),
        Some(TestStruct2 {
            enabled: true,
            level: 7,
            name: "seven".into()
        })
    );
    assert_eq!(st.status_text.get(), "ready");
    assert_eq!(
        st.summary.get(),
        TestStruct2 {
            enabled: false,
            level: 65535,
            name: "max".into()
        }
    );
    assert_eq!(st.pair.get(), [0.5, -0.25]);
    assert_eq!(st.nested.label.get(), "label");
    assert_eq!(st.nested.enum_hint.get(), TestEnum::C);
    assert_eq!(w.small_unsigned.get(), 255);
    assert_eq!(w.small_signed.get(), -128);
    assert_eq!(w.short.get(), -32768);
    assert_eq!(w.wide.get(), u64::MAX);
    assert_eq!(w.single.get(), -0.125);
    assert_eq!(w.tuple.get(), (-7, "tuple".to_string(), true));
    assert_eq!(
        w.list.get(),
        [
            TestStruct2 {
                enabled: true,
                level: 1,
                name: "a".into()
            },
            TestStruct2 {
                enabled: false,
                level: 2,
                name: "b".into()
            }
        ]
    );
    assert_eq!(
        w.table.get(),
        HashMap::from([("pi".to_string(), 3.5), ("neg".to_string(), -0.5)])
    );
    assert_eq!(
        w.keyed_enum.get(),
        HashMap::from([(TestEnum::A, 1), (TestEnum::C, 3)])
    );
    assert_eq!(w.optional_enum.get(), Some(TestEnum2::Z));
    assert_eq!(w.bytes.get(), [0, 127, 255]);

    v.bool_value.set(false);
    v.count.set(654_321);
    v.ratio.set(-0.75);
    v.queued_progress.set(0.125);
    v.title.set("client ✓".into());
    v.optional_value.set(None);
    v.fixed_numbers.set([9, 8, 7]);
    v.test_enum.set(TestEnum::A);
    v.nested.secondary_choice.set(TestEnum2::Y);
    v.nested.selected_enum.set(None);
    c.point.set(TestStruct {
        x: 0.5,
        y: -0.5,
        label: "client".into(),
    });
    c.optional_struct.set(None);
    w.small_unsigned.set(1);
    w.small_signed.set(127);
    w.short.set(32767);
    w.wide.set(0);
    w.single.set(0.5);
    w.tuple.set((0, String::new(), false));
    w.list.set(Vec::new());
    w.table.set(HashMap::new());
    w.keyed_enum.set(HashMap::from([(TestEnum::B, 2)]));
    w.optional_enum.set(None);
    state.signals.empty_signal.emit(());
    state.signals.number_signal.emit(-2.5);
    state.signals.enum_signal.emit(TestEnum::C);
    w.pair_signal.emit((1.5, TestEnum::B));
    // The servers record a mismatch as an error, which fails the test harness.
    s.command.emit(31u32);
    phase(s, 31);
}

fn collections_wire(state: &State) {
    let s = &state.integration;
    s.command.emit(32u32);
    phase(s, 32);
    assert_eq!(state.value_vec.items.get(), [59, 60, 61, 7, 8]);
    assert_eq!(state.value_vec.items.len(), 5);
    assert_eq!(
        state.value_map.items.get(),
        std::collections::HashMap::from([(1, 11), (3, 30)])
    );
}

fn numeric_wire(state: &State) {
    let s = &state.integration;
    s.command.emit(33u32);
    phase(s, 33);
    let (d, n, m) = (&state.data, &state.numeric, &state.multi_data);
    assert_eq!(d.bytes.get(), Some(vec![20, 30, 4, 5, 6]));
    assert_eq!(d.samples.get(), Some(vec![-1.5, 0.25]));
    assert_eq!(d.nested.buffer.get(), Some(vec![]));
    assert_eq!(n.u8_data.get(), Some(vec![u8::MIN, 0, u8::MAX]));
    assert_eq!(n.i8_data.get(), Some(vec![i8::MIN, 0, i8::MAX]));
    assert_eq!(n.u16_data.get(), Some(vec![u16::MIN, 0, u16::MAX]));
    assert_eq!(n.i16_data.get(), Some(vec![i16::MIN, 0, i16::MAX]));
    assert_eq!(n.u32_data.get(), Some(vec![u32::MIN, 0, u32::MAX]));
    assert_eq!(n.i32_data.get(), Some(vec![i32::MIN, 0, i32::MAX]));
    assert_eq!(n.u64_data.get(), Some(vec![u64::MIN, 0, u64::MAX]));
    assert_eq!(n.i64_data.get(), Some(vec![i64::MIN, 0, i64::MAX]));
    assert_eq!(n.f32_data.get(), Some(vec![f32::MIN, 0.0, f32::MAX]));
    assert_eq!(n.f64_data.get(), Some(vec![f64::MIN, 0.0, f64::MAX]));
    assert_eq!(m.bytes.get(1), Some(vec![1, 2, 3]));
    assert_eq!(m.bytes.get(2), None);
    assert_eq!(m.samples.get(7), Some(vec![0.5]));
    assert_eq!(m.nested.buffer.get(3), Some(vec![4, 6]));
}

fn meta(scale: f32, label: &str, shape: &[u32]) -> egui_states_test_schema::data::HeaderMeta {
    egui_states_test_schema::data::HeaderMeta {
        scale,
        label: label.into(),
        shape: shape.to_vec(),
    }
}

/// Typed Data headers: the server sets them on commands 35 and 36, and a
/// reconnecting client gets the stored ones.
fn data_headers(port: u16, state: &State, connection: Connection) {
    let s = &state.integration;
    let h = &state.headers;
    // Data is not set until the server sets it, with its header.
    assert_eq!(h.series.get_with_header(), None);
    assert_eq!(h.transient.get_with_header(), None);
    s.command.emit(35u32);
    phase(s, 35);
    // The header states use the low-priority lane, so the phase can arrive
    // before them. The servers change `transient` last and the lane keeps
    // their order, so once it is in, so are the other changes.
    assert_eq!(
        wait("transient data", || h.transient.get_with_header()),
        (vec![9], meta(9.0, "transient", &[1]))
    );
    h.series.read_with_header(|entry| {
        let (values, header) = entry.expect("series is set");
        assert_eq!(values, [1.0, 2.0, 3.0]);
        assert_eq!(header, &meta(1.5, "series", &[3]));
    });
    assert_eq!(h.keyed.header(1), Some(meta(1.0, "first", &[1])));
    h.keyed.read_with_header(2, |entry| {
        assert_eq!(entry, Some((&[8][..], &meta(3.0, "renamed", &[]))));
    });
    once(
        "take with header",
        (vec![5], meta(0.5, "take", &[1])),
        || h.take.take_with_header(),
    );
    once(
        "keyed take with header",
        (vec![6], meta(0.25, "keyed take", &[])),
        || h.keyed_take.take_with_header(4),
    );

    s.command.emit(36u32);
    phase(s, 36);
    // As for command 35: the servers reset `transient` last.
    wait("transient reset", || {
        h.transient.get_with_header().is_none().then_some(())
    });
    // A clear keeps the data set, with an empty buffer; a reset does not.
    assert_eq!(
        h.series.get_with_header(),
        Some((vec![], meta(4.0, "cleared", &[0])))
    );
    assert_eq!(h.keyed.header(1), None);
    assert_eq!(h.keyed.get(2), Some(vec![8]));
    assert_eq!(h.transient.get_with_header(), None);

    drop(connection);
    let (next, _connection) = connect(port);
    let h = &next.headers;
    // Each state arrives in a message of its own, so wait for both.
    wait("stored headers for a new client", || {
        (h.series.header() == Some(meta(4.0, "cleared", &[0]))
            && h.keyed.header(2) == Some(meta(3.0, "renamed", &[])))
        .then_some(())
    });
    assert_eq!(h.series.get(), Some(vec![]));
    assert_eq!(h.transient.get_with_header(), None);
    assert_eq!(h.keyed.header(1), None);
    once(
        "cached take with its header",
        (vec![5], meta(0.5, "take", &[1])),
        || h.take.take_with_header(),
    );
}

/// Applies every queued texture change to `textures`, like a painter would.
fn apply_texture_deltas(
    context: &egui::Context,
    textures: &mut std::collections::HashMap<egui::TextureId, egui::ColorImage>,
) {
    let mut delta = context.tex_manager().write().take_delta();
    for (id, changes) in delta.set.drain() {
        for change in changes {
            let egui::ImageData::Color(image) = &change.image;
            match change.pos {
                None => {
                    textures.insert(id, (**image).clone());
                }
                Some([x, y]) => {
                    let texture = textures.get_mut(&id).expect("patch for a missing texture");
                    let [width, height] = image.resolution();
                    let texture_width = texture.width();
                    let texture_pixels = texture.pixels_mut();
                    for row in 0..height {
                        for column in 0..width {
                            texture_pixels[(y + row) * texture_width + x + column] =
                                image.pixels()[row * width + column];
                        }
                    }
                }
            }
        }
    }
    // The deltas were applied above instead of by a painter.
    delta.clear();
}

fn rgba(texture: &egui::ColorImage) -> Vec<[u8; 4]> {
    texture
        .pixels()
        .iter()
        .map(|pixel| pixel.to_array())
        .collect()
}

/// Server images reach the client textures, including partial updates, an
/// update split into parts, and sparse key removal. The client creates its textures from the server's
/// images, with no setup before connecting. The servers use opaque pixels
/// only.
fn images_wire(port: u16) {
    let context = egui::Context::default();
    let (state, _connection) = connect_client(ClientBuilder::<State>::new(context.clone(), port));
    let s = &state.integration;
    s.command.emit(34u32);
    phase(s, 34);

    assert_eq!(state.image.image.get_size(), Some([3, 2]));
    // `images` uses the low-priority lane, so the phase can arrive before the
    // removal. The servers send the removal once the split update of key 7
    // is acknowledged, so once the removal is in, so is that update.
    wait("sparse image removal", || {
        (state.image.images.indices() == [7]).then_some(())
    });
    assert_eq!(state.image.images.get_size(7), Some([2, 2]));

    let mut textures = std::collections::HashMap::new();
    apply_texture_deltas(&context, &mut textures);
    let pixel = |r: u8| [r, r + 1, r + 2, 255];
    let image = &textures[&state.image.image.get_id().unwrap()];
    assert_eq!(image.resolution(), [3, 2]);
    assert_eq!(
        rgba(image),
        [
            pixel(0),
            pixel(3),
            pixel(6),
            pixel(9),
            pixel(200),
            pixel(210)
        ]
    );
    let sparse = &textures[&state.image.images.get_id(7).unwrap()];
    assert_eq!(rgba(sparse), [[4, 5, 6, 255]; 4]);
}

/// A second client replaces the first one, which observes the disconnect and
/// learns why.
fn takeover(port: u16) {
    let (_first_state, first) = connect(port);
    let (second_state, _second) = connect(port);
    wait("replaced client disconnect", || {
        (first.0.get_state() == ConnectionState::Disconnected).then_some(())
    });
    assert_eq!(first.0.last_reason(), Some(CloseReason::Replaced));
    barrier(&second_state.integration);
}

/// With the `Reject` policy a second client is refused as busy and the first
/// one stays connected; once it leaves, the next client gets in.
fn busy_client(port: u16) {
    let (state, first) = connect(port);
    let builder = ClientBuilder::<State>::new(egui::Context::default(), port);
    let hash = builder.get_version_hash();
    let (refused, client) = builder.version(hash).build();
    client.connect();
    let reason = wait("busy refusal", || client.last_reason());
    assert_eq!(reason, CloseReason::Busy);
    assert_eq!(client.get_state(), ConnectionState::Failed);
    assert_eq!(
        refused.integration.value.get(),
        0,
        "a refused client received synchronized state"
    );
    barrier(&state.integration);
    assert_eq!(first.0.get_state(), ConnectionState::Connected);

    drop(first);
    let (next_state, _next) =
        connect_client(ClientBuilder::<State>::new(egui::Context::default(), port));
    barrier(&next_state.integration);
}

/// A client that connects is granted the active role. One that asks for the
/// passive role is refused as full, since this server admits no passive
/// clients, and tries again after the busy delay; the active client is not
/// disturbed.
fn client_roles(port: u16) {
    let (state, connection) = connect(port);
    assert_eq!(connection.0.role(), Role::Active);

    let busy_delay = Duration::from_millis(400);
    let builder = ClientBuilder::<State>::new(egui::Context::default(), port);
    let hash = builder.get_version_hash();
    let (_viewer_state, viewer) = builder
        .version(hash)
        .reconnect(Reconnect {
            busy_delay,
            ..Reconnect::default()
        })
        .build();
    let viewer = Connection(viewer);
    viewer.0.connect_as(Role::Passive);
    assert_eq!(viewer.0.role(), Role::Passive);
    wait("full refusal", || {
        (viewer.0.get_state() == ConnectionState::Reconnecting).then_some(())
    });
    let refused = Instant::now();
    assert_eq!(viewer.0.last_reason(), Some(CloseReason::Full));

    // The next attempt starts once the busy delay has passed. The state is
    // read without sleeping, so the short attempt on loopback is not missed.
    let deadline = refused + busy_delay + Duration::from_secs(5);
    while viewer.0.get_state() == ConnectionState::Reconnecting {
        assert!(Instant::now() < deadline, "the viewer did not try again");
        std::hint::spin_loop();
    }
    let waited = refused.elapsed();
    assert!(
        waited >= busy_delay - Duration::from_millis(50),
        "the viewer tried again after {waited:?}"
    );
    wait("second full refusal", || {
        (viewer.0.get_state() == ConnectionState::Reconnecting).then_some(())
    });
    assert_eq!(viewer.0.last_reason(), Some(CloseReason::Full));
    assert_eq!(viewer.0.role(), Role::Passive);

    barrier(&state.integration);
    assert_eq!(connection.0.get_state(), ConnectionState::Connected);
}

/// Connects a passive client of the shared states and waits for its first
/// synchronization.
fn connect_passive(port: u16) -> (State, Connection) {
    let builder = builder(port);
    let hash = builder.get_version_hash();
    let (state, client) = builder.version(hash).build();
    let connection = Connection(client);
    wait("passive connection", || {
        connection.0.connect_as(Role::Passive);
        (connection.0.get_state() == ConnectionState::Connected).then_some(())
    });
    assert_eq!(connection.0.role(), Role::Passive);
    wait("passive synchronization", || {
        (state.integration.value.get() == 7).then_some(())
    });
    (state, connection)
}

/// An active client and two passive ones. The passive clients receive what
/// the active client's commands change, of every state kind; their own
/// writes change nothing locally.
fn passive_clients(port: u16) {
    let (state, connection) = connect(port);
    let viewers = [connect_passive(port), connect_passive(port)];
    assert_eq!(connection.0.role(), Role::Active);
    for (viewer, _) in &viewers {
        viewer.integration.value.set(99);
        viewer.integration.value.edit(|value| *value = 98);
        assert_eq!(
            viewer.integration.value.get(),
            7,
            "a passive write was stored"
        );
        assert_eq!(viewer.integration.cached.take(), Some(vec![8, 9]));
    }

    let s = &state.integration;
    for command in [1u32, 2] {
        s.command.emit(command);
    }
    barrier(s);
    collections_wire(&state);
    numeric_wire(&state);
    s.command.emit(34u32);
    phase(s, 34);
    // Every state kind converges on the passive clients.
    for (viewer, _) in &viewers {
        let v = &viewer.integration;
        wait("passive value", || (v.value.get() == 21).then_some(()));
        wait("passive items", || {
            v.items.read(|items| (items == &[1, 2, 21]).then_some(()))
        });
        wait("passive phase", || (v.phase.get() == 34).then_some(()));
        wait("passive collections", || {
            (viewer.value_vec.items.get() == state.value_vec.items.get()
                && viewer.value_map.items.get() == state.value_map.items.get())
            .then_some(())
        });
        wait("passive data", || {
            (viewer.data.bytes.get() == state.data.bytes.get()
                && viewer.numeric.f64_data.get() == state.numeric.f64_data.get()
                && viewer.multi_data.bytes.get(1) == state.multi_data.bytes.get(1)
                && viewer.multi_data.bytes.get(2).is_none())
            .then_some(())
        });
        wait("passive images", || {
            (viewer.image.image.get_size() == Some([3, 2])
                && viewer.image.images.indices() == [7]
                && viewer.image.images.get_size(7) == Some([2, 2]))
            .then_some(())
        });
    }
    passive_takes(s, &viewers);
    assert_eq!(connection.0.get_state(), ConnectionState::Connected);
}

/// Takes made after the passive clients joined reach each of them: value,
/// data and data-multi takes, a cached take that replaces the cache, an
/// uncached one, and the removals and resets of a data-multi take.
fn passive_takes(s: &IntegrationState, viewers: &[(State, Connection)]) {
    // Value, unit, data and data-multi takes.
    s.command.emit(3u32);
    for (viewer, _) in viewers {
        let v = &viewer.integration;
        once("passive value take", String::from("payload"), || {
            v.take.take()
        });
        once("passive unit take", (), || v.empty.take());
        once("passive data take", vec![0, 1, 255], || v.data.take());
        once("passive multi take", vec![100, 200], || v.multi.take(7));
        once("passive empty multi take", Vec::<u16>::new(), || {
            v.multi.take(42)
        });
    }

    // A cached take replaces the cache; a cached key is removed and another
    // cached. The removal comes before the new key on the client, so once
    // the new key is there the removed one, cached when the viewer joined,
    // is gone.
    s.command.emit(20u32);
    for (viewer, _) in viewers {
        let v = &viewer.integration;
        once("passive cached replacement", vec![31, 32], || {
            v.cached.take()
        });
        wait("passive new cached key", || {
            v.cached_multi.is_some(513).then_some(())
        });
        assert!(!v.cached_multi.is_some(91), "a removed cached key stayed");
    }

    // An uncached take, and a reset that drops the key left untaken.
    s.command.emit(21u32);
    for (viewer, _) in viewers {
        let v = &viewer.integration;
        once("passive uncached take", vec![41], || v.cached.take());
        wait("passive reset of cached keys", || {
            (!v.cached_multi.is_some(513)).then_some(())
        });
    }

    // Keys set and one of them removed, then a reset of the rest.
    s.command.emit(22u32);
    for (viewer, _) in viewers {
        let v = &viewer.integration;
        wait("passive multi key", || v.multi.is_some(900).then_some(()));
        wait("passive removal of a key", || {
            (!v.multi.is_some(7)).then_some(())
        });
    }
    s.command.emit(23u32);
    for (viewer, _) in viewers {
        let v = &viewer.integration;
        wait("passive reset of the keys", || {
            (!v.multi.is_some(900)).then_some(())
        });
    }
    s.command.emit(22u32);
    for (viewer, _) in viewers {
        let v = &viewer.integration;
        once("passive take after a reset", vec![9], || v.multi.take(900));
    }
}

/// With the `Passive` policy, a second client that asks for the active role
/// joins as a passive client; a third is refused as full.
fn passive_policy(port: u16) {
    let (_state, connection) = connect(port);
    let builder = builder(port);
    let hash = builder.get_version_hash();
    let (second_state, second) = builder.version(hash).build();
    let second = Connection(second);
    wait("second connection", || {
        second.0.connect();
        (second.0.get_state() == ConnectionState::Connected).then_some(())
    });
    assert_eq!(second.0.role(), Role::Passive);
    wait("second synchronization", || {
        (second_state.integration.value.get() == 7).then_some(())
    });
    let builder = ClientBuilder::<State>::new(egui::Context::default(), port);
    let hash = builder.get_version_hash();
    let (_third_state, third) = builder.version(hash).build();
    third.connect_as(Role::Passive);
    let reason = wait("full refusal", || third.last_reason());
    assert_eq!(reason, CloseReason::Full);
    assert_eq!(connection.0.get_state(), ConnectionState::Connected);
    assert_eq!(connection.0.role(), Role::Active);
}

/// The server's connect-request callback refuses the first client, which
/// learns why, and accepts the next one.
fn connect_request(port: u16) {
    let builder = ClientBuilder::<State>::new(egui::Context::default(), port);
    let hash = builder.get_version_hash();
    let (refused, client) = builder.version(hash).build();
    client.connect();
    let reason = wait("refusal", || client.last_reason());
    assert_eq!(reason, CloseReason::Refused);
    assert_eq!(client.get_state(), ConnectionState::Failed);
    assert_eq!(
        refused.integration.value.get(),
        0,
        "a refused client received synchronized state"
    );

    let (state, _connection) = connect(port);
    barrier(&state.integration);
}

/// A client with a mismatched layout version is refused without affecting the
/// connected client. The servers check that the refusal was logged.
fn rejected_client(port: u16) {
    let (state, connection) = connect(port);
    let builder = ClientBuilder::<State>::new(egui::Context::default(), port);
    let wrong_version = builder.get_version_hash() ^ 1;
    let (rejected, client) = builder.version(wrong_version).build();
    let rejected_connection = Connection(client);
    let until = Instant::now() + Duration::from_millis(500);
    while Instant::now() < until {
        rejected_connection.0.connect();
        assert_eq!(
            rejected.integration.value.get(),
            0,
            "a rejected client received synchronized state"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // A reason is reported only once the attempt has failed.
    let reason = wait("rejected client failure", || {
        rejected_connection.0.last_reason()
    });
    assert_eq!(reason, CloseReason::VersionMismatch);
    assert_eq!(rejected_connection.0.get_state(), ConnectionState::Failed);
    let error = rejected_connection.0.last_error().unwrap();
    assert!(error.contains("another application version"), "{error}");
    barrier(&state.integration);
    assert!(connection.0.get_state() == ConnectionState::Connected);
}
