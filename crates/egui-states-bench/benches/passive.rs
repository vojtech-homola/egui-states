//! What passive clients cost the active one.
//!
//! Every case runs the same workloads with one active client and a different
//! set of passive clients, and reports the active client's numbers; the
//! passive clients only watch.
//!
//! - `single`: a server that admits no passive client, the reference.
//! - `multi idle`: a server that admits passive clients, with none connected.
//! - `keep up x1`, `keep up x3`, `keep up x12`, `keep up x20`: passive clients
//!   on loopback.
//! - `slow`: one passive client behind a 2 Mbit/s link with 20 ms each way.
//! - `stalled`: one passive client that reads the first synchronization and
//!   then never reads again; the heartbeat is off, so it stays.
//! - `keep up x1 (no heartbeat)`: `keep up x1` without the heartbeat, the
//!   reference for `stalled`.
//!
//! Workloads: the idle round trip of `latency` (client `Value` -> server
//! callback -> `Static`), the `value x1` and `static x16` bursts of `burst`,
//! a burst of `Value` writes from the active client (`client val`),
//! a burst of item sets of a 64-item `VecState`,
//! a burst of 1 KiB `Data` adds, sparse replacements in that buffer,
//! a stream of 64-line updates of a 4 MiB
//! image as fast as the active client acknowledges them, and 4 MiB image sets
//! at 30 per second, of which it reports each set's latency at the active
//! client. Each workload reports the active client's time and how much later
//! the passive clients that keep up had the final state; the case ends with
//! snapshot counts, peak bytes per turn and statistics for take journals.
//!
//! ```sh
//! cargo bench -p egui_states_bench --bench passive
//! # Repeats per workload, and the links of the active client as
//! # `Mbit/s[:one-way delay in ms]`; 0 means no relay.
//! EGUI_PASSIVE_REPEATS=9 EGUI_PASSIVE_LINKS=0,1000:0.1 cargo bench -p egui_states_bench --bench passive
//! # Only some cases.
//! EGUI_PASSIVE_CASES="single,keep up x1" cargo bench -p egui_states_bench --bench passive
//! EGUI_PASSIVE_CASES="keep up x1 (no heartbeat),stalled" cargo bench -p egui_states_bench --bench passive
//! ```

use std::net::Ipv4Addr;
use std::thread;
use std::time::{Duration, Instant};

use egui_states::bench_support::{StalledPassive, passive_counts, stalled_passive};
use egui_states::server::{self, CallbackHandle, ImageFormat, StateServer};
use egui_states::{Client, ClientBuilder, ConnectionState, Role, State, StatesCreator};
use egui_states_bench::{Link, free_port, relay, wait_until};

/// Workload runs per case, unless `EGUI_PASSIVE_REPEATS` says otherwise.
const REPEATS: usize = 5;
/// Round trips per run of the round-trip workload.
const ROUND_TRIPS: usize = 200;
/// Sets per run of the value and static bursts.
const SMALL_BURST: u64 = 20_000;
/// Active-client `Value` writes per run of the client-value burst.
const CLIENT_VALUE_BURST: u64 = 5_000;
/// Items of the list whose items the item burst sets in turn.
const ITEMS: usize = 64;
/// Adds per run of the `Data` burst, of 1 KiB each.
const DATA_ADDS: usize = 2_000;
/// Scattered writes in the buffer populated by the preceding data burst.
const PATCHES: usize = 512;
const PATCH_STRIDE: usize = DATA_ADDS * 1024 / PATCHES;
/// The image of the update and set streams: 1024 x 1024 RGBA, 4 MiB.
const SIDE: usize = 1024;
/// Rows of one update.
const UPDATE_ROWS: usize = 64;
/// Updates per run of the update stream.
const UPDATES: u64 = 100;
/// Sets per run of the set stream, at `SET_RATE` per second.
const SETS: u64 = 30;
const SET_RATE: f64 = 30.0;

const NAMES: [&str; 16] = [
    "s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "s12", "s13", "s14",
    "s15",
];

struct PassiveStates {
    value: egui_states::Value<u64>,
    statics: Vec<egui_states::Static<u64>>,
    input: egui_states::Value<u64>,
    echo: egui_states::Static<u64>,
    data: egui_states::Data<u8>,
    image: egui_states::Image<u64>,
    frames: egui_states::Image<u64>,
    items: egui_states::VecState<u64>,
}

impl State for PassiveStates {
    const NAME: &'static str = "PassiveStates";

    fn new(c: &mut impl StatesCreator) -> Self {
        Self {
            value: c.value("value", 0),
            statics: NAMES.iter().map(|name| c.add_static(name, 0)).collect(),
            input: c.value("input", 0),
            echo: c.add_static("echo", 0),
            data: c.data("data"),
            image: c.image("image"),
            frames: c.image("frames"),
            items: c.vec("items"),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Passives {
    None,
    KeepUp(usize),
    Slow,
    Stalled,
}

struct Case {
    label: &'static str,
    max_passive: usize,
    heartbeat: bool,
    passives: Passives,
}

const CASES: [Case; 9] = [
    Case {
        label: "single",
        max_passive: 0,
        heartbeat: true,
        passives: Passives::None,
    },
    Case {
        label: "multi idle",
        max_passive: 4,
        heartbeat: true,
        passives: Passives::None,
    },
    Case {
        label: "keep up x1",
        max_passive: 4,
        heartbeat: true,
        passives: Passives::KeepUp(1),
    },
    Case {
        label: "keep up x3",
        max_passive: 4,
        heartbeat: true,
        passives: Passives::KeepUp(3),
    },
    Case {
        label: "keep up x12",
        max_passive: 16,
        heartbeat: true,
        passives: Passives::KeepUp(12),
    },
    Case {
        label: "keep up x20",
        max_passive: 24,
        heartbeat: true,
        passives: Passives::KeepUp(20),
    },
    Case {
        label: "slow",
        max_passive: 4,
        heartbeat: true,
        passives: Passives::Slow,
    },
    Case {
        label: "keep up x1 (no heartbeat)",
        max_passive: 4,
        heartbeat: false,
        passives: Passives::KeepUp(1),
    },
    Case {
        label: "stalled",
        max_passive: 4,
        heartbeat: false,
        passives: Passives::Stalled,
    },
];

struct Server {
    server: StateServer,
    value: server::Value<u64>,
    input: server::Value<u64>,
    statics: Vec<server::Static<u64>>,
    data: server::Data<u8>,
    image: server::Image<u64>,
    frames: server::Image<u64>,
    items: server::VecState<u64>,
    port: u16,
    _echo: CallbackHandle,
}

fn start_server(case: &Case) -> Server {
    let mut options = server::ServerOptions::new();
    options.max_passive_clients = case.max_passive;
    if !case.heartbeat {
        options.heartbeat_timeout = None;
    }
    let server = StateServer::with_options(options).expect("server");
    let value = server::Value::new(&server, "root.value", 0_u64, false).expect("value");
    let statics = NAMES
        .iter()
        .map(|name| server::Static::new(&server, format!("root.{name}"), 0_u64).expect("static"))
        .collect();
    let input = server::Value::new(&server, "root.input", 0_u64, true).expect("input");
    let echo = server::Static::new(&server, "root.echo", 0_u64).expect("echo");
    let data = server::Data::<u8>::new(&server, "root.data", false).expect("data");
    let image = server::Image::<u64>::new(&server, "root.image", false).expect("image");
    let frames = server::Image::<u64>::new(&server, "root.frames", false).expect("frames");
    let items = server::VecState::<u64>::new(&server, "root.items").expect("items");
    server.finalize().expect("finalize");
    let pixels = vec![0x40; SIDE * SIDE * 4];
    for image in [&image, &frames] {
        image
            .set_with_header(&pixels, [SIDE, SIDE], ImageFormat::ColorAlpha, &0, false)
            .expect("image");
    }
    data.set(&[0], false).expect("data");
    items.set(vec![0; ITEMS]).expect("items");
    let port = free_port();
    server
        .start(port, Some(Ipv4Addr::LOCALHOST), None)
        .expect("start");
    let echo = input.connect(move |value| {
        let _ = echo.set(value);
    });
    Server {
        server,
        value,
        input,
        statics,
        data,
        image,
        frames,
        items,
        port,
        _echo: echo,
    }
}

fn connect(port: u16, role: Role) -> (PassiveStates, Client) {
    let (states, client) = ClientBuilder::<PassiveStates>::new(egui::Context::default(), port)
        .description(match role {
            Role::Active => "active",
            Role::Passive => "passive",
        })
        .build();
    client.connect_as(role);
    wait_until("connection", || {
        client.get_state() == ConnectionState::Connected
    });
    assert_eq!(client.role(), role, "the server granted another role");
    (states, client)
}

/// What every client holds once a workload is done.
#[derive(Clone, Copy)]
enum Final {
    Echo(u64),
    Value(u64),
    ClientValue(u64),
    Static(usize, u64),
    /// The data's length and its first byte, which marks the repetition.
    Data(usize, u8),
    Patches(u64),
    Image(u64),
    Frame(u64),
    Item(usize, u64),
}

impl Final {
    fn reached(self, states: &PassiveStates) -> bool {
        match self {
            Self::Echo(echo) => states.echo.get() == echo,
            Self::Value(value) => states.value.get() == value,
            Self::ClientValue(value) => states.input.get() == value,
            Self::Static(index, value) => states.statics[index].get() == value,
            Self::Data(len, marker) => states
                .data
                .read(|data| data.is_some_and(|data| data.len() == len && data[0] == marker)),
            Self::Patches(marker) => states.data.read(|data| {
                data.is_some_and(|data| {
                    let bytes = marker.to_le_bytes();
                    (0..PATCHES).rev().all(|i| {
                        let offset = i * PATCH_STRIDE;
                        data.get(offset..offset + bytes.len()) == Some(bytes.as_slice())
                    })
                })
            }),
            Self::Image(header) => states.image.header() == Some(header),
            Self::Frame(header) => states.frames.header() == Some(header),
            Self::Item(index, value) => states.items.get_item(index) == Some(value),
        }
    }
}

/// The workloads, run against one server and its clients.
struct Bench {
    server: Server,
    active: (PassiveStates, Client),
    passives: Vec<(PassiveStates, Client)>,
    /// Whether to wait for the passive clients after each workload.
    wait_passives: bool,
    clients: usize,
    /// The next unused value; every set sends a new one.
    next: u64,
    update_rows: Vec<u8>,
    frame: Vec<u8>,
    /// The median of the last round-trip workload.
    round_trip: Duration,
    /// The median latency of a set of the last set workload.
    set_latency: Duration,
}

impl Bench {
    fn next(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// Runs `workload`, then waits until the active client holds what it
    /// returns; returns the time the active client took and how much longer
    /// the passive clients took.
    fn measure(
        &mut self,
        workload: impl FnOnce(&mut Self) -> Final,
    ) -> (Duration, Option<Duration>) {
        let start = Instant::now();
        let target = workload(self);
        match target {
            Final::ClientValue(value) => {
                wait_until("the server", || self.server.input.get().ok() == Some(value));
            }
            _ => wait_until("the active client", || target.reached(&self.active.0)),
        }
        let active = start.elapsed();
        let passive = self.wait_passives.then(|| {
            let done = Instant::now();
            for (states, _) in &self.passives {
                wait_until("a passive client", || target.reached(states));
            }
            done.elapsed()
        });
        // A dropped viewer would flatter the numbers.
        assert_eq!(self.server.server.clients().len(), self.clients);
        (active, passive)
    }

    fn round_trips(&mut self) -> Final {
        let mut samples = Vec::with_capacity(ROUND_TRIPS);
        for _ in 0..ROUND_TRIPS {
            let next = self.next();
            let start = Instant::now();
            self.active.0.input.set_signal(next);
            wait_until("echo", || self.active.0.echo.get() == next);
            samples.push(start.elapsed());
            thread::sleep(Duration::from_millis(2));
        }
        samples.sort();
        self.round_trip = samples[samples.len() / 2];
        Final::Echo(self.next)
    }

    fn value_burst(&mut self) -> Final {
        for _ in 0..SMALL_BURST {
            let next = self.next();
            self.server.value.set(next).expect("value");
        }
        Final::Value(self.next)
    }

    fn client_value_burst(&mut self) -> Final {
        for _ in 0..CLIENT_VALUE_BURST {
            let next = self.next();
            self.active.0.input.set(next);
        }
        Final::ClientValue(self.next)
    }

    fn static_burst(&mut self) -> Final {
        let mut last = 0;
        for i in 0..SMALL_BURST as usize {
            let next = self.next();
            last = i % NAMES.len();
            self.server.statics[last].set(next).expect("static");
        }
        Final::Static(last, self.next)
    }

    fn item_burst(&mut self) -> Final {
        let mut last = 0;
        for i in 0..SMALL_BURST as usize {
            let next = self.next();
            last = i % ITEMS;
            self.server.items.set_item(last, next).expect("item");
        }
        Final::Item(last, self.next)
    }

    fn data_burst(&mut self) -> Final {
        // Every repetition starts with a byte of its own, so a client that
        // still holds the previous one has not caught up.
        let marker = self.next() as u8;
        self.server.data.set(&[marker], false).expect("data");
        let add = vec![0x33; 1024];
        for _ in 0..DATA_ADDS {
            self.server.data.add(&add, false).expect("data add");
        }
        Final::Data(1 + DATA_ADDS * 1024, marker)
    }

    fn sparse_patches(&mut self) -> Final {
        let marker = self.next();
        for i in 0..PATCHES {
            self.server
                .data
                .replace(&marker.to_le_bytes(), i * PATCH_STRIDE, false)
                .expect("data replacement");
        }
        Final::Patches(marker)
    }

    fn update_stream(&mut self) -> Final {
        let mut header = 0;
        for i in 0..UPDATES as usize {
            header = self.next();
            let origin = [i * UPDATE_ROWS % SIDE, 0];
            self.server
                .image
                .update_with_header(
                    &self.update_rows,
                    origin,
                    [UPDATE_ROWS, SIDE],
                    ImageFormat::ColorAlpha,
                    &header,
                    false,
                    None,
                    false,
                )
                .expect("image update");
        }
        Final::Image(header)
    }

    fn set_stream(&mut self) -> Final {
        let start = Instant::now();
        let mut header = 0;
        let mut samples = Vec::with_capacity(SETS as usize);
        for i in 0..SETS {
            let due = start + Duration::from_secs_f64(i as f64 / SET_RATE);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                thread::sleep(wait);
            }
            header = self.next();
            let set = Instant::now();
            self.server
                .frames
                .set_with_header(
                    &self.frame,
                    [SIDE, SIDE],
                    ImageFormat::ColorAlpha,
                    &header,
                    false,
                )
                .expect("image set");
            // The latency of this set at the active client.
            wait_until("the set", || self.active.0.frames.header() == Some(header));
            samples.push(set.elapsed());
        }
        samples.sort();
        self.set_latency = samples[samples.len() / 2];
        Final::Frame(header)
    }
}

type Workload = fn(&mut Bench) -> Final;

const WORKLOADS: [(&str, Workload); 9] = [
    ("round trip", Bench::round_trips),
    ("value x1", Bench::value_burst),
    ("client val", Bench::client_value_burst),
    ("static x16", Bench::static_burst),
    ("vec items", Bench::item_burst),
    ("data adds", Bench::data_burst),
    ("patches", Bench::sparse_patches),
    ("updates", Bench::update_stream),
    ("sets", Bench::set_stream),
];

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

fn median(mut samples: Vec<Duration>) -> (Duration, Duration, Duration) {
    samples.sort();
    (
        samples[samples.len() / 2],
        samples[0],
        *samples.last().unwrap(),
    )
}

fn run_case(case: &Case, link: Option<Link>, repeats: usize) {
    let server = start_server(case);
    let active_port = link.map_or(server.port, |link| relay(server.port, link));
    let active = connect(active_port, Role::Active);
    let mut passives = Vec::new();
    let mut stalled: Option<StalledPassive> = None;
    match case.passives {
        Passives::None => {}
        Passives::KeepUp(count) => {
            for _ in 0..count {
                passives.push(connect(active_port, Role::Passive));
            }
        }
        Passives::Slow => {
            let slow = Link::parse("2:20").unwrap();
            passives.push(connect(relay(server.port, slow), Role::Passive));
        }
        Passives::Stalled => stalled = Some(stalled_passive(server.port)),
    }
    let clients = 1 + passives.len() + usize::from(stalled.is_some());
    // Let the first synchronization settle.
    thread::sleep(Duration::from_millis(500));
    let mut bench = Bench {
        server,
        active,
        passives,
        wait_passives: matches!(case.passives, Passives::KeepUp(_)),
        clients,
        next: 0,
        update_rows: vec![0x77; UPDATE_ROWS * SIDE * 4],
        frame: vec![0x99; SIDE * SIDE * 4],
        round_trip: Duration::ZERO,
        set_latency: Duration::ZERO,
    };
    println!("== {}", case.label);
    for (label, workload) in WORKLOADS {
        let mut active = Vec::new();
        let mut passive = Vec::new();
        for _ in 0..repeats {
            let (took, behind) = bench.measure(workload);
            // A round trip's or a set's own time, not that of the run.
            active.push(match label {
                "round trip" => bench.round_trip,
                "sets" => bench.set_latency,
                _ => took,
            });
            passive.extend(behind);
        }
        let (mid, low, high) = median(active);
        let behind = if passive.is_empty() {
            String::new()
        } else {
            format!("  passive +{:8.3} ms", ms(median(passive).0))
        };
        println!(
            "{label:<11} median {:9.3} ms  spread {:9.3} .. {:9.3} ms{behind}",
            ms(mid),
            ms(low),
            ms(high),
        );
    }
    if case.passives == Passives::Slow {
        // The slow viewer catches up once the workloads are over.
        let start = Instant::now();
        let target = Final::Frame(bench.next);
        let caught_up = (0..12000).any(|_| {
            thread::sleep(Duration::from_millis(10));
            target.reached(&bench.passives[0].0)
        });
        println!(
            "slow passive {} after {:.1} s",
            if caught_up {
                "caught up"
            } else {
                "still behind"
            },
            start.elapsed().as_secs_f64()
        );
    }
    if let Some(counts) = passive_counts(&bench.server.server) {
        let mib = |bytes: usize| bytes as f64 / (1024.0 * 1024.0);
        println!(
            "passive tasks: {} snapshots, peak {:.1} MiB per turn, {:.1} MiB in a take journal",
            counts.snapshots,
            mib(counts.peak_in_flight),
            mib(counts.peak_pending),
        );
        println!(
            "take queues: {} control limits, {} encoding gaps",
            counts.control_limit, counts.encoding_gap,
        );
    }
    bench.active.1.disconnect();
    for (_, client) in &bench.passives {
        client.disconnect();
    }
    drop(stalled);
    bench.server.server.stop();
}

fn main() {
    let repeats = std::env::var("EGUI_PASSIVE_REPEATS")
        .ok()
        .and_then(|repeats| repeats.parse().ok())
        .unwrap_or(REPEATS);
    let links = std::env::var("EGUI_PASSIVE_LINKS").unwrap_or_else(|_| "0".into());
    // Accept the original label before splitting the comma-separated list.
    let only = std::env::var("EGUI_PASSIVE_CASES")
        .ok()
        .map(|s| s.replace("keep up x1, no heartbeat", "keep up x1 (no heartbeat)"));
    if let Some(only) = &only {
        for name in only.split(',').map(str::trim) {
            assert!(
                CASES.iter().any(|case| case.label == name),
                "unknown EGUI_PASSIVE_CASES entry {name:?}"
            );
        }
    }
    for link in links.split(',').map(Link::parse) {
        println!(
            "=== {}",
            link.map_or("loopback".to_string(), |link| link.label())
        );
        for case in &CASES {
            if only
                .as_ref()
                .is_some_and(|only| !only.split(',').any(|name| name.trim() == case.label))
            {
                continue;
            }
            run_case(case, link, repeats);
        }
    }
}
