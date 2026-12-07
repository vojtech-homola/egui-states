use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use tokio::net::TcpListener;
use tokio::runtime::Builder;

use crate::event::Event;
use crate::file_transfer::TransferProfile;
use crate::file_transfer::engine::{Engine, Role, Side};
use crate::hashing::{MAX_RESERVED_ID, NoHashMap, generate_value_id};
use crate::protocol::close::{self, Close};
use crate::protocol::data::DataType;
use crate::protocol::{ServerHeader, check_value_size, serialize};
use crate::server_core::admission::{AdmissionSettings, ClientInfo, ClientPolicy};
use crate::server_core::file_transfer::{TransferEndpoint, record_event};
use crate::server_core::http::origin::OriginPolicy;
use crate::server_core::http::web::{LoadError, WebSite, WebSlot};
use crate::server_core::net::heartbeat::Heartbeat;
use crate::server_core::net::sender::{MessageReceiver, MessageSender};
use crate::server_core::net::session::{self, CloseSlot, Seat};
use crate::server_core::net::transport::SocketListener;
use crate::server_core::passive::{Class, Hub, Mirror, Mirrored};
use crate::server_core::signals::SignalsManager;
use crate::server_core::states::data::{Data, DataMulti};
use crate::server_core::states::data_take::{DataMultiTake, DataTake};
use crate::server_core::states::image::multi::ImageMulti;
use crate::server_core::states::image::single::Image;
use crate::server_core::states::map::ValueMap;
use crate::server_core::states::query::QueryCore;
use crate::server_core::states::request::RequestCore;
use crate::server_core::states::value::{SignalCore, ValueCore, ValueStaticCore, ValueTakeCore};
use crate::server_core::states::vec::ValueList;
#[cfg(feature = "tls")]
use crate::server_core::tls::TlsIdentity;

pub(crate) trait SyncTrait: Sync + Send {
    fn sync(&self) -> Result<(), ()>;
}

pub(crate) trait Acknowledge: Sync + Send {
    fn acknowledge(&self);

    /// Acknowledges a transfer of one key of a keyed state, which the client
    /// acknowledges per key.
    fn acknowledge_key(&self, key: u32) {
        let _ = key;
        self.acknowledge();
    }

    fn reset(&self) {
        self.acknowledge();
    }
}

/// A registered state of any kind.
#[derive(Clone)]
pub(crate) enum StateRef {
    Value(Arc<ValueCore>),
    ValueTake(Arc<ValueTakeCore>),
    Static(Arc<ValueStaticCore>),
    Signal(Arc<SignalCore>),
    Request(Arc<RequestCore>),
    Query(Arc<QueryCore>),
    Vec(Arc<ValueList>),
    Map(Arc<ValueMap>),
    Image(Arc<Image>),
    ImageMulti(Arc<ImageMulti>),
    Data(Arc<Data>),
    DataMulti(Arc<DataMulti>),
    DataTake(Arc<DataTake>),
    DataMultiTake(Arc<DataMultiTake>),
    // The front-ends reach endpoints through the transfer engine; only the
    // Python registry reads these.
    #[cfg_attr(not(feature = "python"), allow(dead_code))]
    Download(Arc<TransferEndpoint>),
    #[cfg_attr(not(feature = "python"), allow(dead_code))]
    Upload(Arc<TransferEndpoint>),
}

impl StateRef {
    /// Where the kind is synchronized with a newly connected client; kinds
    /// go in this order, images before data. Signals are not synchronized.
    fn sync_rank(&self) -> Option<u8> {
        Some(match self {
            Self::ValueTake(_) => 0,
            Self::Value(_) => 1,
            Self::Static(_) => 2,
            Self::Image(_) => 3,
            Self::ImageMulti(_) => 4,
            Self::Map(_) => 5,
            Self::Vec(_) => 6,
            Self::Data(_) => 7,
            Self::DataMulti(_) => 8,
            Self::DataTake(_) => 9,
            Self::DataMultiTake(_) => 10,
            Self::Signal(_)
            | Self::Request(_)
            | Self::Query(_)
            | Self::Download(_)
            | Self::Upload(_) => {
                return None;
            }
        })
    }

    fn sync(&self) -> Option<Arc<dyn SyncTrait>> {
        Some(match self {
            Self::Value(state) => state.clone(),
            Self::ValueTake(state) => state.clone(),
            Self::Static(state) => state.clone(),
            Self::Vec(state) => state.clone(),
            Self::Map(state) => state.clone(),
            Self::Image(state) => state.clone(),
            Self::ImageMulti(state) => state.clone(),
            Self::Data(state) => state.clone(),
            Self::DataMulti(state) => state.clone(),
            Self::DataTake(state) => state.clone(),
            Self::DataMultiTake(state) => state.clone(),
            Self::Signal(_)
            | Self::Request(_)
            | Self::Query(_)
            | Self::Download(_)
            | Self::Upload(_) => {
                return None;
            }
        })
    }

    /// The kinds passive clients receive, with how they are served.
    fn passive(&self) -> Option<Mirrored> {
        Some(match self {
            Self::Value(state) => (state.clone(), Class::Small),
            Self::ValueTake(state) => (state.clone(), Class::Small),
            Self::Static(state) => (state.clone(), Class::Small),
            Self::Vec(state) => (state.clone(), Class::Small),
            Self::Map(state) => (state.clone(), Class::Small),
            Self::Image(state) => (state.clone(), Class::Bulk),
            Self::ImageMulti(state) => (state.clone(), Class::Bulk),
            Self::Data(state) => (state.clone(), Class::Bulk),
            Self::DataMulti(state) => (state.clone(), Class::Bulk),
            Self::DataTake(state) => (state.clone(), Class::Bulk),
            Self::DataMultiTake(state) => (state.clone(), Class::Bulk),
            Self::Signal(_)
            | Self::Request(_)
            | Self::Query(_)
            | Self::Download(_)
            | Self::Upload(_) => return None,
        })
    }

    /// The kinds the client acknowledges.
    fn ack(&self) -> Option<Arc<dyn Acknowledge>> {
        Some(match self {
            Self::Value(state) => state.clone(),
            Self::ValueTake(state) => state.clone(),
            Self::Image(state) => state.clone(),
            Self::ImageMulti(state) => state.clone(),
            Self::Data(state) => state.clone(),
            Self::DataMulti(state) => state.clone(),
            Self::DataTake(state) => state.clone(),
            Self::DataMultiTake(state) => state.clone(),
            Self::Static(_)
            | Self::Vec(_)
            | Self::Map(_)
            | Self::Signal(_)
            | Self::Request(_)
            | Self::Query(_)
            | Self::Download(_)
            | Self::Upload(_) => return None,
        })
    }
}

/// Every registered state, by id. An id belongs to one state of one kind.
#[derive(Clone, Default)]
pub(crate) struct StatesList {
    pub(crate) states: NoHashMap<u64, StateRef>,
}

impl StatesList {
    fn contains_id(&self, id: u64) -> bool {
        id <= MAX_RESERVED_ID || self.states.contains_key(&id)
    }

    fn get_server_list(&self) -> ServerStatesList {
        let mut server_list = ServerStatesList::default();
        let mut sync = Vec::new();
        for (id, state) in self.states.iter() {
            match state {
                StateRef::Value(value) => {
                    server_list.values.insert(*id, value.clone());
                }
                StateRef::Signal(signal) => {
                    server_list.signals.insert(*id, signal.clone());
                }
                StateRef::Request(request) => {
                    server_list.requests.insert(*id, request.clone());
                }
                StateRef::Query(query) => {
                    server_list.queries.insert(*id, query.clone());
                }
                _ => {}
            }
            if let Some(ack) = state.ack() {
                server_list.ack.insert(*id, ack);
            }
            if let (Some(rank), Some(state)) = (state.sync_rank(), state.sync()) {
                sync.push((rank, state));
            }
        }
        // Stable, so the states of one kind keep the map's order.
        sync.sort_by_key(|(rank, _)| *rank);
        server_list.sync = sync.into_iter().map(|(_, state)| state).collect();
        server_list
    }
}

/// Typed lookups of registered states; a state of another kind is reported
/// like a missing one.
#[cfg(feature = "server")]
macro_rules! getters {
    ($($name:ident: $variant:ident($ty:ty)),* $(,)?) => {
        $(
            pub(crate) fn $name(&self, id: u64) -> Option<Arc<$ty>> {
                match self.states.states.get(&id) {
                    Some(StateRef::$variant(state)) => Some(state.clone()),
                    _ => None,
                }
            }
        )*
    };
}

/// The data type for a protocol type id.
fn data_type(type_id: u8) -> Result<DataType, String> {
    DataType::from_id(type_id).map_err(|_| "Invalid data type id".to_string())
}

#[derive(Clone, Default)]
pub(crate) struct ServerStatesList {
    pub(crate) values: NoHashMap<u64, Arc<ValueCore>>,
    pub(crate) signals: NoHashMap<u64, Arc<SignalCore>>,
    pub(crate) requests: NoHashMap<u64, Arc<RequestCore>>,
    pub(crate) queries: NoHashMap<u64, Arc<QueryCore>>,
    pub(crate) ack: NoHashMap<u64, Arc<dyn Acknowledge>>,
    pub(crate) sync: Vec<Arc<dyn SyncTrait>>,
}

/// Why [`Server::start`] failed.
#[derive(Debug)]
pub(crate) enum StartError {
    /// The server is in the wrong lifecycle phase: not finalized, in an
    /// undefined state, or already running with other settings.
    InvalidState(String),
    /// The socket could not be bound or configured, or the runtime or thread
    /// could not be started.
    Io(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::InvalidState(message) | StartError::Io(message) => f.write_str(message),
        }
    }
}

/// Settings of a running server.
struct Listening {
    /// The address `start` was called with; its port may be 0.
    requested: SocketAddrV4,
    /// The address the listener is bound to.
    bound: SocketAddrV4,
    token: Option<String>,
}

impl Listening {
    /// Checks a repeated `start` against the active settings.
    ///
    /// The address matches the requested one or the bound one, so a server
    /// started on port 0 also accepts the port it was given. The message never
    /// contains a token.
    fn check(&self, addr: SocketAddrV4, token: &Option<String>) -> Result<(), StartError> {
        if addr != self.requested && addr != self.bound {
            return Err(StartError::InvalidState(format!(
                "the server is already running on {}; stop it before starting it on {addr}",
                self.bound
            )));
        }
        if *token != self.token {
            return Err(StartError::InvalidState(
                "the server is already running with a different token; stop it before \
                 changing the token"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

enum RunnerState {
    Running(thread::JoinHandle<MessageReceiver>, Listening),
    Stopped(MessageReceiver),
    Undefined,
}

impl RunnerState {
    fn take(&mut self) -> Self {
        std::mem::replace(self, RunnerState::Undefined)
    }
}

/// The TLS settings, as every front-end passes them.
#[derive(Clone, Copy, Default)]
pub(crate) struct TlsSettings<'a> {
    /// Whether clients connect with TLS.
    pub(crate) enabled: bool,
    /// A PEM certificate chain, server certificate first; `None` generates a
    /// self-signed certificate.
    pub(crate) cert: Option<&'a Path>,
    /// The PEM private key of `cert`.
    pub(crate) key: Option<&'a Path>,
}

/// The settings a server reads when it starts, as every front-end passes
/// them.
pub(crate) struct ServerConfig {
    /// The application version clients must present, if any.
    version: Option<u64>,
    /// `None` disables the heartbeat.
    heartbeat: Option<Heartbeat>,
    /// The absolute directory of the web page that `start_web` serves.
    web_path: Option<PathBuf>,
    origins: Arc<OriginPolicy>,
    /// How file transfers share the connection.
    transfer_profile: TransferProfile,
    /// Who may connect while another client is connected.
    admission: AdmissionSettings,
    /// `None` when TLS is off.
    #[cfg(feature = "tls")]
    tls: Option<TlsIdentity>,
}

impl ServerConfig {
    /// Checks the settings.
    ///
    /// A relative `web_path` is resolved against the current directory now,
    /// so a later change of the current directory does not move the page; the
    /// directory itself is not read here. `allowed_origins` are the browser
    /// pages that may connect besides pages the server serves itself on an
    /// IP address or local network name: `scheme://host[:port]` patterns,
    /// where `*` matches any scheme, part of the host, or port.
    ///
    /// With TLS on, the certificate is generated or read here, so its
    /// fingerprint is known before the server starts. Unreadable certificate
    /// files are an [`LoadError::Io`]; everything else is invalid.
    pub(crate) fn new(
        version: Option<u64>,
        heartbeat: Option<Heartbeat>,
        web_path: Option<&Path>,
        allowed_origins: &[String],
        transfer_profile: TransferProfile,
        admission: AdmissionSettings,
        tls: TlsSettings<'_>,
    ) -> Result<Self, LoadError> {
        if admission.request_timeout.is_zero() {
            return Err(LoadError::Invalid(
                "the connect request timeout must be greater than zero".to_string(),
            ));
        }
        if admission.policy == ClientPolicy::Passive && admission.max_passive == 0 {
            return Err(LoadError::Invalid(
                "the Passive client policy needs max_passive_clients above 0".to_string(),
            ));
        }
        let web_path = web_path
            .map(|path| {
                std::path::absolute(path).map_err(|e| {
                    LoadError::Invalid(format!("invalid web page path {}: {e}", path.display()))
                })
            })
            .transpose()?;
        #[cfg(feature = "tls")]
        let tls = TlsIdentity::from_settings(&tls)?;
        #[cfg(feature = "tls")]
        let secure = tls.is_some();
        #[cfg(not(feature = "tls"))]
        let secure = {
            if tls.enabled || tls.cert.is_some() || tls.key.is_some() {
                return Err(LoadError::Invalid(
                    "TLS support is not compiled in; enable the `tls` feature of egui_states"
                        .to_string(),
                ));
            }
            false
        };
        let origins = OriginPolicy::new(allowed_origins, secure).map_err(LoadError::Invalid)?;
        Ok(Self {
            version,
            heartbeat,
            web_path,
            origins: Arc::new(origins),
            transfer_profile,
            admission,
            #[cfg(feature = "tls")]
            tls,
        })
    }

    /// The defaults: the default heartbeat, no web page and the default
    /// browser access.
    #[cfg(test)]
    pub(crate) fn with_version(version: Option<u64>) -> Self {
        Self {
            version,
            heartbeat: Some(Heartbeat::default()),
            web_path: None,
            origins: Arc::default(),
            transfer_profile: TransferProfile::default(),
            admission: AdmissionSettings::default(),
            #[cfg(feature = "tls")]
            tls: None,
        }
    }
}

pub(crate) struct Server {
    connected: Arc<AtomicBool>,
    /// Why the server ends the current connection.
    close: CloseSlot,
    /// The connected client: written before `connected` turns `true` and
    /// cleared after it turned `false`, so it holds the client whenever
    /// `connected` is `true`.
    seat: Seat,
    stop_event: Event,
    sender: MessageSender,
    states: StatesList,
    states_server: Option<ServerStatesList>,
    signals: SignalsManager,
    config: ServerConfig,
    web: WebSlot,
    /// The engine of the file transfer endpoints.
    transfers: Engine,
    /// Whether any state uses the low-priority lane.
    low_priority: bool,
    /// The passive connections; `None` when the server admits none.
    hub: Option<Arc<Hub>>,
    /// The mirrored states, by mirror index, with how they are served. The
    /// hub refers to them weakly; the server keeps them.
    mirrored: Vec<Mirrored>,

    /// Held by `start` and `stop` for their whole run, including the join of
    /// the server thread, so they never overlap. Nothing that a connected
    /// client needs, like `update` or `is_connected`, takes it.
    runner_state: Mutex<RunnerState>,
}

/// Binds `addr` and builds the runtime whose thread will serve it.
///
/// Returns the runtime, the listener registered with it and the bound address.
fn listen(
    addr: SocketAddrV4,
) -> Result<(tokio::runtime::Runtime, TcpListener, SocketAddrV4), StartError> {
    let listener = std::net::TcpListener::bind(addr)
        .map_err(|error| StartError::Io(format!("binding failed: {error:?}")))?;
    let bound = match listener.local_addr() {
        Ok(std::net::SocketAddr::V4(bound)) => bound,
        // Binding an IPv4 address always reports an IPv4 one.
        Ok(std::net::SocketAddr::V6(_)) => addr,
        Err(error) => {
            return Err(StartError::Io(format!(
                "failed to read the listener address: {error:?}"
            )));
        }
    };
    listener
        .set_nonblocking(true)
        .map_err(|error| StartError::Io(format!("failed to configure listener: {error:?}")))?;

    let runtime = Builder::new_multi_thread()
        .thread_name("ServerRuntime")
        .enable_io()
        .enable_time()
        .worker_threads(2)
        .thread_keep_alive(Duration::from_hours(1))
        .build()
        .map_err(|_| StartError::Io("Failed to create server runtime".to_string()))?;
    let listener = {
        let _guard = runtime.enter();
        TcpListener::from_std(listener)
    }
    .map_err(|error| StartError::Io(format!("failed to initialize listener: {error:?}")))?;
    Ok((runtime, listener, bound))
}

impl Server {
    pub(crate) fn new(config: ServerConfig) -> Self {
        let hub = (config.admission.max_passive > 0).then(Hub::new);
        let connected = Arc::new(AtomicBool::new(false));
        let (sender, rx) = MessageSender::new();
        let signals = SignalsManager::new();
        let transfers = Engine::new(Side::Server, None);
        transfers.set_limits(config.transfer_profile.limits());
        let event_signals = signals.clone();
        transfers.set_event_hook(Arc::new(move |event| record_event(event, &event_signals)));

        Self {
            connected,
            close: CloseSlot::default(),
            seat: Seat::default(),
            stop_event: Event::new(),
            sender,
            states: StatesList::default(),
            states_server: None,
            signals,
            config,
            web: WebSlot::default(),
            transfers,
            low_priority: false,
            hub,
            mirrored: Vec::new(),
            runner_state: Mutex::new(RunnerState::Stopped(rx)),
        }
    }

    pub(crate) fn finalize(&mut self) -> Option<StatesList> {
        match self.states_server {
            Some(_) => None,
            None => {
                let states_server = self.states.get_server_list();
                self.states_server = Some(states_server);
                if let Some(hub) = &self.hub {
                    hub.install(&self.mirrored);
                }
                Some(self.states.clone())
            }
        }
    }

    pub(crate) fn get_signals_manager(&self) -> SignalsManager {
        self.signals.clone()
    }

    /// Starts the server on its dedicated thread.
    ///
    /// Starting a running server with the same address and token succeeds
    /// without effect; other settings return [`StartError::InvalidState`].
    ///
    /// This method must not be called from inside a Tokio runtime. The server
    /// creates and owns a Tokio runtime, which must be allowed to shut down on
    /// a non-async thread.
    pub(crate) fn start(
        &self,
        addr: SocketAddrV4,
        token: Option<String>,
    ) -> Result<(), StartError> {
        let mut state = self.runner_state.lock();
        let runner_state = match state.take() {
            RunnerState::Running(handle, _) if handle.is_finished() => match handle.join() {
                Ok(rx) => RunnerState::Stopped(rx),
                Err(_) => RunnerState::Undefined,
            },
            state => state,
        };

        match (runner_state, &self.states_server) {
            (RunnerState::Running(handle, listening), _) => {
                let checked = listening.check(addr, &token);
                *state = RunnerState::Running(handle, listening);
                checked
            }
            (RunnerState::Stopped(rx), Some(states_server)) => {
                let (runtime, listener, bound) = match listen(addr) {
                    Ok(listening) => listening,
                    Err(error) => {
                        *state = RunnerState::Stopped(rx);
                        return Err(error);
                    }
                };

                let sender = self.sender.clone();
                let connected = self.connected.clone();
                let close = self.close.clone();
                let seat = self.seat.clone();
                let stop_event = self.stop_event.clone();
                let values = states_server.clone();
                let signals = self.signals.clone();
                let web = self.web.clone();
                let heartbeat = self.config.heartbeat;
                let policy = self.config.admission.policy;
                let request_timeout = self.config.admission.request_timeout;
                let transfers = self.transfers.clone();
                let low_priority = self.low_priority;
                let passives = self.hub.clone();
                let max_passive = self.config.admission.max_passive;
                #[cfg(feature = "tls")]
                let tls = self.config.tls.as_ref().map(|tls| tls.acceptor.clone());

                let listening = Listening {
                    requested: addr,
                    bound,
                    token: token.clone(),
                };
                let handshake = session::Handshake {
                    version: self.config.version,
                    token,
                    origins: self.config.origins.clone(),
                };

                let passive_rt = if max_passive > 0 {
                    Some(
                        Builder::new_multi_thread()
                            .thread_name("StatesPassive")
                            .enable_time()
                            .worker_threads(1)
                            .build()
                            .map_err(|_| {
                                StartError::Io("Failed to create passive runtime".to_string())
                            })?,
                    )
                } else {
                    None
                };
                let passive_handle = passive_rt.as_ref().map(|rt| rt.handle().clone());

                let server_thread = thread::Builder::new().name("StatesServer".to_string());
                stop_event.clear();
                let thread_handle_res = server_thread.spawn(move || {
                    let rx = runtime.block_on(async move {
                        let session = session::Session {
                            sender,
                            connected,
                            close,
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
                            passive_runtime: passive_handle,
                            #[cfg(test)]
                            faults: Default::default(),
                        };
                        let listener = SocketListener::new(listener);
                        #[cfg(feature = "tls")]
                        let listener = listener.with_tls(tls);
                        session::run(listener, rx, stop_event, handshake, web, session).await
                    });
                    // The sockets of passive clients stay registered with this
                    // runtime; shutting it down makes any stuck passive I/O
                    // fail before the passive runtime shuts down.
                    runtime.shutdown_timeout(Duration::from_secs(1));
                    if let Some(passive_rt) = passive_rt {
                        passive_rt.shutdown_timeout(Duration::from_secs(1));
                    }
                    rx
                });

                match thread_handle_res {
                    Err(_) => {
                        *state = RunnerState::Undefined;
                        Err(StartError::Io(
                            "Failed to start server thread, server is in undefined state"
                                .to_string(),
                        ))
                    }
                    Ok(thread_handle) => {
                        *state = RunnerState::Running(thread_handle, listening);
                        Ok(())
                    }
                }
            }
            (RunnerState::Undefined, _) => Err(StartError::InvalidState(
                "Server is in undefined state".to_string(),
            )),
            (stopped, None) => {
                *state = stopped;
                Err(StartError::InvalidState(
                    "Server has not been finalized".to_string(),
                ))
            }
        }
    }

    /// Stops the server and waits for its thread to finish.
    pub(crate) fn stop(&self) {
        let mut state = self.runner_state.lock();
        match state.take() {
            RunnerState::Stopped(rx) => {
                *state = RunnerState::Stopped(rx);
            }
            RunnerState::Running(handle, _) => {
                // The passive clients start closing at once; the run loop
                // closes those it admits until it sees the stop.
                if let Some(hub) = &self.hub {
                    hub.close_all(Close::new(close::SERVER_STOPPED, "server stopped"));
                }
                self.close_with(close::SERVER_STOPPED, "server stopped");
                self.connected.store(false, Ordering::Release);
                self.stop_event.set();
                self.sender.close();

                *state = match handle.join() {
                    Ok(rx) => RunnerState::Stopped(rx),
                    Err(_) => RunnerState::Undefined,
                };
            }
            RunnerState::Undefined => {}
        }
    }

    /// Disconnects a client: the active one with `None`, otherwise the
    /// client of the connection numbered `serial`, active or passive. A
    /// client that has left already is ignored.
    pub(crate) fn disconnect_client(&self, serial: Option<u64>) {
        // Held while closing, so a client taking over meanwhile is not the
        // one disconnected.
        let seat = self.seat.lock();
        if let Some(serial) = serial
            && seat.as_ref().map(ClientInfo::serial) != Some(serial)
        {
            drop(seat);
            if let Some(hub) = &self.hub {
                let close = Close::new(
                    close::CLOSED_BY_SERVER,
                    "the server disconnected the client",
                );
                hub.close_one(serial, close);
            }
            return;
        }
        if self.connected.load(Ordering::Acquire) {
            self.close_with(
                close::CLOSED_BY_SERVER,
                "the server disconnected the client",
            );
            self.connected.store(false, Ordering::Release);
            self.sender.close();
        }
    }

    /// The counters of the passive connections, or `None` when the server
    /// admits no passive client.
    #[cfg(any(all(test, feature = "client"), feature = "bench"))]
    pub(crate) fn passive_counts(
        &self,
    ) -> Option<crate::server_core::passive::stats::PassiveCounts> {
        self.hub.as_ref().map(|hub| hub.stats.counts())
    }

    /// The connected clients: the active one first, exactly while
    /// [`Self::is_connected`] holds, then the passive ones in the order they
    /// joined.
    pub(crate) fn clients(&self) -> Vec<ClientInfo> {
        let mut clients = session::seated(&self.seat, &self.connected);
        if let Some(hub) = &self.hub {
            clients.extend(hub.infos());
        }
        clients
    }

    /// Records why the server ends the current connection, if a client is
    /// connected; the writer sends it in its close frame.
    fn close_with(&self, code: u16, reason: &str) {
        if self.connected.load(Ordering::Acquire) {
            *self.close.lock() = Some(Close::new(code, reason));
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.address().is_some()
    }

    /// Returns the address the server listens on while it is running.
    ///
    /// With port 0 this is the port the system assigned. While `stop` is
    /// joining the server thread this waits for it, unless `stop` has already
    /// signalled the thread.
    pub(crate) fn address(&self) -> Option<SocketAddrV4> {
        if self.stop_event.is_set() {
            return None;
        }
        match &*self.runner_state.lock() {
            RunnerState::Running(handle, listening)
                if !handle.is_finished() && !self.stop_event.is_set() =>
            {
                Some(listening.bound)
            }
            _ => None,
        }
    }

    /// Whether the active client is connected; passive clients do not
    /// count.
    pub(crate) fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Replaces the served web page, or stops serving it with `None`.
    ///
    /// The setting applies to connections accepted afterwards and is kept
    /// while the server is stopped.
    pub(crate) fn set_web(&self, site: Option<WebSite>) {
        *self.web.write() = site.map(Arc::new);
    }

    /// Returns whether a web page is being served.
    pub(crate) fn is_web_running(&self) -> bool {
        self.web.read().is_some()
    }

    /// Returns the configured absolute web page directory, served or not.
    pub(crate) fn web_path(&self) -> Option<PathBuf> {
        self.config.web_path.clone()
    }

    /// The SHA-256 fingerprint of the TLS certificate, in lowercase
    /// hexadecimal; `None` when TLS is off.
    pub(crate) fn tls_fingerprint(&self) -> Option<String> {
        #[cfg(feature = "tls")]
        return self.config.tls.as_ref().map(|tls| tls.fingerprint.clone());
        #[cfg(not(feature = "tls"))]
        None
    }

    /// Asks the client to repaint after `duration` seconds, or at once.
    ///
    /// The request follows everything queued before it. With low-priority
    /// states that means one request per lane: the lanes are sent
    /// independently, so a single request could reach the client before a
    /// low-priority change made earlier, and nothing would repaint when that
    /// change arrives.
    pub(crate) fn update(&self, duration: Option<f32>) -> Result<(), ()> {
        if let Some(hub) = &self.hub {
            hub.repaint(duration.unwrap_or(0.0));
        }
        if self.connected.load(Ordering::Acquire) {
            let duration = duration.unwrap_or(0.0);
            let header = ServerHeader::Update(duration);
            self.sender.send(serialize(&header)?);
            if self.low_priority {
                self.sender.lane(true).send(serialize(&header)?);
            }
        }
        Ok(())
    }

    /// Registers the state `make` creates from `name`'s id and its mirror;
    /// `kind` names the state in the duplicate error. A mirrored state of
    /// `low_priority` is served after the others by the passive clients.
    fn register(
        &mut self,
        name: &str,
        kind: &str,
        low_priority: bool,
        make: impl FnOnce(u64, Mirror) -> Result<StateRef, String>,
    ) -> Result<u64, String> {
        if self.states_server.is_some() {
            return Err("Cannot add new values after server has been finalized".to_string());
        }

        let id = generate_value_id(name);
        if self.states.contains_id(id) {
            return Err(format!("{kind} with id {id} already exists"));
        }
        // The next mirror index; it is taken only if the state is mirrored.
        let mirror = Mirror::new(self.mirrored.len() as u32, self.hub.clone());
        let state = make(id, mirror)?;
        if let Some((passive, class)) = state.passive() {
            let class = match (class, low_priority) {
                (Class::Bulk, true) => Class::LowBulk,
                (class, _) => class,
            };
            self.mirrored.push((passive, class));
        }
        self.states.states.insert(id, state);
        Ok(id)
    }

    /// The sender and the connection flag of a bulk state, which uses the
    /// low-priority lane with `low_priority`.
    fn bulk_channels(&mut self, low_priority: bool) -> (MessageSender, Arc<AtomicBool>) {
        // A name rejected later still counts; the lane is then only idle.
        self.low_priority |= low_priority;
        (self.sender.lane(low_priority), self.connected.clone())
    }

    /// What a new state needs to send and to raise signals.
    fn channels(&self) -> (MessageSender, Arc<AtomicBool>, SignalsManager) {
        (
            self.sender.clone(),
            self.connected.clone(),
            self.signals.clone(),
        )
    }

    pub(crate) fn add_value(
        &mut self,
        name: &str,
        type_id: u32,
        value: Bytes,
        queue: bool,
    ) -> Result<u64, String> {
        let (sender, connected, signals) = self.channels();
        let id = self.register(name, "Value", false, |id, mirror| {
            check_value_size(name, value.len())?;
            Ok(StateRef::Value(ValueCore::mirrored(
                name.to_string(),
                id,
                type_id,
                value,
                sender,
                connected,
                signals,
                mirror,
            )))
        })?;
        if queue {
            self.signals.set_to_queue(id);
        }
        Ok(id)
    }

    pub(crate) fn add_value_take(&mut self, name: &str, type_id: u32) -> Result<u64, String> {
        let (sender, connected, _) = self.channels();
        self.register(name, "ValueTake", false, |id, mirror| {
            Ok(StateRef::ValueTake(ValueTakeCore::mirrored(
                name.to_string(),
                id,
                type_id,
                sender,
                connected,
                mirror,
            )))
        })
    }

    pub(crate) fn add_static(
        &mut self,
        name: &str,
        type_id: u32,
        value: Bytes,
    ) -> Result<u64, String> {
        let (sender, connected, _) = self.channels();
        self.register(name, "Static value", false, |id, mirror| {
            check_value_size(name, value.len())?;
            Ok(StateRef::Static(ValueStaticCore::mirrored(
                name.to_string(),
                id,
                type_id,
                value,
                sender,
                connected,
                mirror,
            )))
        })
    }

    pub(crate) fn add_signal(
        &mut self,
        name: &str,
        type_id: u32,
        queue: bool,
    ) -> Result<u64, String> {
        let (_, _, signals) = self.channels();
        let id = self.register(name, "Signal", false, |id, _| {
            Ok(StateRef::Signal(SignalCore::new(
                name.to_string(),
                id,
                type_id,
                signals,
            )))
        })?;
        if queue {
            self.signals.set_to_queue(id);
        }
        Ok(id)
    }

    /// Registers a request with the request type `req_type` and the answer
    /// type `resp_type`. Its changes are always registered with the signals,
    /// so a request waiting for a worker is never dropped unanswered; the
    /// front-end tells the core whether a handler is set.
    pub(crate) fn add_request(
        &mut self,
        name: &str,
        req_type: u32,
        resp_type: u32,
    ) -> Result<u64, String> {
        let (sender, connected, signals) = self.channels();
        let id = self.register(name, "Request", false, |id, _| {
            Ok(StateRef::Request(RequestCore::new(
                name.to_string(),
                id,
                req_type,
                resp_type,
                sender,
                connected,
                signals,
            )))
        })?;
        self.signals.set_register(id, true, false);
        Ok(id)
    }

    /// Registers a query with the question type `question_type` and the
    /// answer type `answer_type`; `capacity` bounds the stored questions of
    /// `send()` and is at least 1.
    pub(crate) fn add_query(
        &mut self,
        name: &str,
        question_type: u32,
        answer_type: u32,
        capacity: usize,
    ) -> Result<u64, String> {
        if capacity == 0 {
            return Err(format!(
                "the queue capacity of Query '{name}' must be at least 1"
            ));
        }
        let (sender, connected, _) = self.channels();
        self.register(name, "Query", false, |id, _| {
            Ok(StateRef::Query(QueryCore::new(
                name.to_string(),
                id,
                question_type,
                answer_type,
                sender,
                connected,
                capacity,
            )))
        })
    }

    pub(crate) fn add_vec(&mut self, name: &str, type_id: u32) -> Result<u64, String> {
        let (sender, connected, _) = self.channels();
        self.register(name, "Vec", false, |id, mirror| {
            Ok(StateRef::Vec(ValueList::mirrored(
                name.to_string(),
                id,
                type_id,
                sender,
                connected,
                mirror,
            )))
        })
    }

    pub(crate) fn add_map(&mut self, name: &str, type_id: u32) -> Result<u64, String> {
        let (sender, connected, _) = self.channels();
        self.register(name, "Map", false, |id, mirror| {
            Ok(StateRef::Map(ValueMap::mirrored(
                name.to_string(),
                id,
                type_id,
                sender,
                connected,
                mirror,
            )))
        })
    }

    /// Registers an image; `header_type` is the type id of its header,
    /// `None` for an image without one. With `low_priority`, it uses the
    /// low-priority lane.
    pub(crate) fn add_image(
        &mut self,
        name: &str,
        header_type: Option<u32>,
        low_priority: bool,
    ) -> Result<u64, String> {
        let (sender, connected) = self.bulk_channels(low_priority);
        self.register(name, "Image", low_priority, |id, mirror| {
            Ok(StateRef::Image(Image::mirrored(
                name.to_string(),
                id,
                header_type,
                sender,
                connected,
                mirror,
            )))
        })
    }

    /// Registers an image collection; `header_type` is the type id of the
    /// header of each image, `None` for images without one. With
    /// `low_priority`, it uses the low-priority lane.
    pub(crate) fn add_image_multi(
        &mut self,
        name: &str,
        header_type: Option<u32>,
        low_priority: bool,
    ) -> Result<u64, String> {
        let (sender, connected) = self.bulk_channels(low_priority);
        self.register(name, "ImageMulti", low_priority, |id, mirror| {
            Ok(StateRef::ImageMulti(ImageMulti::mirrored(
                name.to_string(),
                id,
                header_type,
                sender,
                connected,
                mirror,
            )))
        })
    }

    /// Registers a data state; `header_type` is the type id of
    /// its header, `None` for a state without one. With `low_priority`, it
    /// uses the low-priority lane.
    pub(crate) fn add_data(
        &mut self,
        name: &str,
        type_id: u8,
        header_type: Option<u32>,
        low_priority: bool,
    ) -> Result<u64, String> {
        let (sender, connected) = self.bulk_channels(low_priority);
        self.register(name, "Data", low_priority, |id, mirror| {
            Ok(StateRef::Data(Data::mirrored(
                name.to_string(),
                id,
                data_type(type_id)?,
                header_type,
                sender,
                connected,
                mirror,
            )))
        })
    }

    /// Registers a data multi state; `header_type` is the type id of
    /// its header, `None` for a state without one. With `low_priority`, it
    /// uses the low-priority lane.
    pub(crate) fn add_data_multi(
        &mut self,
        name: &str,
        type_id: u8,
        header_type: Option<u32>,
        low_priority: bool,
    ) -> Result<u64, String> {
        let (sender, connected) = self.bulk_channels(low_priority);
        self.register(name, "DataMulti", low_priority, |id, mirror| {
            Ok(StateRef::DataMulti(DataMulti::mirrored(
                name.to_string(),
                id,
                data_type(type_id)?,
                header_type,
                sender,
                connected,
                mirror,
            )))
        })
    }

    /// Registers a data take state; `header_type` is the type id of
    /// its header, `None` for a state without one. With `low_priority`, it
    /// uses the low-priority lane.
    pub(crate) fn add_data_take(
        &mut self,
        name: &str,
        type_id: u8,
        header_type: Option<u32>,
        low_priority: bool,
    ) -> Result<u64, String> {
        let (sender, connected) = self.bulk_channels(low_priority);
        self.register(name, "DataTake", low_priority, |id, mirror| {
            Ok(StateRef::DataTake(DataTake::mirrored(
                name.to_string(),
                id,
                data_type(type_id)?,
                header_type,
                sender,
                connected,
                mirror,
            )))
        })
    }

    /// Registers a data multi take state; `header_type` is the type id of
    /// its header, `None` for a state without one. With `low_priority`, it
    /// uses the low-priority lane.
    pub(crate) fn add_data_multi_take(
        &mut self,
        name: &str,
        type_id: u8,
        header_type: Option<u32>,
        low_priority: bool,
    ) -> Result<u64, String> {
        let (sender, connected) = self.bulk_channels(low_priority);
        self.register(name, "DataMultiTake", low_priority, |id, mirror| {
            Ok(StateRef::DataMultiTake(DataMultiTake::mirrored(
                name.to_string(),
                id,
                data_type(type_id)?,
                header_type,
                sender,
                connected,
                mirror,
            )))
        })
    }

    /// The engine of the file transfer endpoints.
    pub(crate) fn transfers(&self) -> &Engine {
        &self.transfers
    }

    /// Registers an endpoint that sends files to the client; `meta_type` is
    /// the type id of its metadata, 0 for none.
    pub(crate) fn add_download(&mut self, name: &str, meta_type: u32) -> Result<u64, String> {
        self.add_transfer(name, "Download", Role::Send, meta_type)
    }

    /// Registers an endpoint that receives files from the client; `meta_type`
    /// is the type id of its metadata, 0 for none.
    pub(crate) fn add_upload(&mut self, name: &str, meta_type: u32) -> Result<u64, String> {
        self.add_transfer(name, "Upload", Role::Receive, meta_type)
    }

    fn add_transfer(
        &mut self,
        name: &str,
        kind: &str,
        role: Role,
        meta_type: u32,
    ) -> Result<u64, String> {
        let id = self.register(name, kind, false, |_, _| {
            let endpoint = Arc::new(TransferEndpoint {
                name: name.to_string(),
            });
            Ok(match role {
                Role::Send => StateRef::Download(endpoint),
                Role::Receive => StateRef::Upload(endpoint),
            })
        })?;
        self.transfers.register(id, role, meta_type);
        self.signals.set_persistent(id);
        Ok(id)
    }

    #[cfg(feature = "server")]
    getters! {
        get_value: Value(ValueCore),
        get_value_take: ValueTake(ValueTakeCore),
        get_static: Static(ValueStaticCore),
        get_signal: Signal(SignalCore),
        get_request: Request(RequestCore),
        get_query: Query(QueryCore),
        get_vec: Vec(ValueList),
        get_map: Map(ValueMap),
        get_image: Image(Image),
        get_image_multi: ImageMulti(ImageMulti),
        get_data: Data(Data),
        get_data_take: DataTake(DataTake),
        get_data_multi: DataMulti(DataMulti),
        get_data_multi_take: DataMultiTake(DataMultiTake),
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc;

    use super::*;

    /// `stop` holds the runner lock while it joins the server thread, and the
    /// front-ends call it under a shared lock. The calls a connected client
    /// needs must not wait for it.
    #[test]
    fn client_calls_do_not_wait_for_a_stop_in_progress() {
        let server = Arc::new(Server::new(ServerConfig::with_version(None)));
        let stopping = server.runner_state.lock();

        let (done, finished) = mpsc::channel();
        let caller = server.clone();
        thread::spawn(move || {
            caller.update(None).unwrap();
            caller.is_connected();
            caller.clients();
            caller.disconnect_client(None);
            let _ = done.send(());
        });
        assert!(
            finished.recv_timeout(Duration::from_secs(2)).is_ok(),
            "a client call waited for the stop"
        );
        drop(stopping);
    }

    /// The receiving ends of a stopped server's lanes.
    fn lanes(server: &Server) -> parking_lot::MappedMutexGuard<'_, MessageReceiver> {
        parking_lot::MutexGuard::map(server.runner_state.lock(), |state| match state {
            RunnerState::Stopped(rx) => rx,
            _ => panic!("the server is not stopped"),
        })
    }

    /// A repaint request follows the changes queued before it in both lanes;
    /// in the normal lane alone it could overtake a low-priority change, and
    /// nothing would repaint when that change arrives.
    #[test]
    fn a_repaint_request_is_queued_in_every_lane_in_use() {
        let repaint = |low_priority: bool| {
            let mut server = Server::new(ServerConfig::with_version(None));
            server.add_image("root.image", None, low_priority).unwrap();
            server.connected.store(true, Ordering::Release);
            server.update(None).unwrap();
            let mut lanes = lanes(&server);
            (
                lanes.normal.try_recv().is_ok(),
                lanes.low.try_recv().is_ok(),
            )
        };
        assert_eq!(repaint(false), (true, false));
        assert_eq!(repaint(true), (true, true));
    }
}
