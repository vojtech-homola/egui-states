//! Native server lifecycle and callback-worker management.

use std::any::Any;
use std::collections::HashMap;
use std::io::Write as _;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::panic::{AssertUnwindSafe, Location, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak, mpsc};
use std::thread;
use std::time::Duration;

use bytes::Bytes;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::protocol::{deserialize_value, serialize};
use crate::server_core::admission::{AdmissionSettings, ClientInfo, Request};
use crate::server_core::net::heartbeat::Heartbeat;
use crate::server_core::server::{Server as CoreServer, ServerConfig, TlsSettings};
use crate::server_core::signals::{
    CLIENT_MESSAGE_ID, Claim, ON_CONNECT_ID, ON_CONNECT_REQUEST_ID, ON_DISCONNECT_ID,
    SignalsManager as CoreSignalsManager,
};
use crate::server_core::states::data::{Data as CoreData, DataMulti as CoreDataMulti};
use crate::server_core::states::data_take::{
    DataMultiTake as CoreDataMultiTake, DataTake as CoreDataTake,
};
use crate::server_core::states::image::multi::ImageMulti as CoreImageMulti;
use crate::server_core::states::image::single::Image as CoreImage;
use crate::server_core::states::map::ValueMap as CoreMap;
use crate::server_core::states::query::QueryCore as CoreQuery;
use crate::server_core::states::request::RequestCore as CoreRequest;
use crate::server_core::states::value::{
    SignalCore as CoreSignal, ValueCore as CoreValue, ValueStaticCore as CoreStatic,
    ValueTakeCore as CoreValueTake,
};
use crate::server_core::states::vec::ValueList as CoreVec;
use crate::{ObjectType, Typed};

use super::ConnectRequest;
use super::callbacks::{
    Argument, CallbackEntry, CallbackFailure, CallbackHandle, CallbackRegistry, CallbackResult,
    Describe, StateName,
};
use super::data::DataElement;
use super::{Result, ServerError, ServerOptions};

#[derive(Clone)]
/// Native WebSocket server that owns synchronized states and callback workers.
///
/// The lifecycle is: register every state, call [`Self::finalize`], call
/// [`Self::start`] with connection settings, and finally call [`Self::stop`] or
/// drop the last clone. A stopped server may be restarted with different
/// connection settings.
/// Generated server bindings perform registration and finalization for you.
///
/// State handles and [`CallbackHandle`]s do not keep the server alive; only
/// `StateServer` clones do. A callback that captures a clone therefore keeps
/// the server running until its `CallbackHandle` is dropped.
pub struct StateServer {
    inner: Arc<ServerInner>,
}

pub(super) struct ServerInner {
    pub(super) server: RwLock<CoreServer>,
    pub(super) signals: CoreSignalsManager,
    pub(super) callbacks: CallbackRegistry,
    /// Kind and path of every state that takes callbacks, such as
    /// `Value root.values.title`, and how it describes its value, if its
    /// callbacks receive one, for the messages of their failures.
    names: Mutex<HashMap<u64, StateName>>,
    workers: Mutex<Vec<thread::JoinHandle<()>>>,
    /// Disconnects once every signal worker has dropped its sender, i.e. once
    /// all of them have returned. Used to bound teardown without `join`ing.
    worker_exit: Mutex<Option<mpsc::Receiver<()>>>,
    worker_count: usize,
    shutdown_timeout: Duration,
}

impl Drop for ServerInner {
    fn drop(&mut self) {
        self.signals.close();
        // Before waiting on the workers, so a callback still running cannot
        // queue changes either.
        self.callbacks.clear(&self.signals);
        self.server.get_mut().stop();

        // A worker only observes the closed signals between callbacks, so one
        // that is inside a blocking callback cannot be waited on unboundedly --
        // `Drop` must not hang. Wait for all of them to return, then detach
        // whatever is left. Detaching is safe: a worker holds only a `Weak` to
        // this struct plus `Arc` clones (signals, shutdown flag, the callback
        // itself), so it stays sound after this struct is gone.
        let all_workers_returned = match self.worker_exit.get_mut().take() {
            // Nobody ever sends, so `Disconnected` means every worker has
            // dropped its sender and returned.
            Some(exit) => matches!(
                exit.recv_timeout(self.shutdown_timeout),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ),
            None => true,
        };

        let workers = std::mem::take(self.workers.get_mut());
        if !all_workers_returned {
            return;
        }

        // Every worker has returned, so these joins are non-blocking. Skip the
        // current thread: `drop` can run on a worker when it releases the last
        // strong reference, and joining yourself is not allowed.
        let current_thread = thread::current().id();
        for worker in workers {
            if worker.thread().id() != current_thread {
                let _ = worker.join();
            }
        }
    }
}

impl StateServer {
    /// Creates a server with default options.
    pub fn new() -> Result<Self> {
        Self::with_options(ServerOptions::new())
    }

    /// Creates a server with explicit application, worker, heartbeat, web
    /// page, browser access, file transfer, client policy, and TLS options.
    ///
    /// With [`ServerOptions::tls`], this generates the certificate or reads
    /// the supplied one.
    ///
    /// # Errors
    ///
    /// Returns an error if the heartbeat timeout is zero, the web page path
    /// cannot be made absolute (for example because it is empty), an allowed origin
    /// is malformed, the connect request timeout is zero, or the client policy
    /// is [`ClientPolicy::Passive`](super::ClientPolicy::Passive) while
    /// [`ServerOptions::max_passive_clients`] is 0. With TLS, it also
    /// fails if only one of the certificate and key is given, either is given
    /// without [`ServerOptions::tls`], a file cannot be read or holds no valid
    /// PEM certificate or unencrypted key, the key does not belong to the
    /// certificate, or the `tls` feature is off.
    pub fn with_options(options: ServerOptions) -> Result<Self> {
        let heartbeat = Heartbeat::new(options.heartbeat_timeout).map_err(ServerError::new)?;
        let tls = TlsSettings {
            enabled: options.tls,
            cert: options.tls_cert.as_deref(),
            key: options.tls_key.as_deref(),
        };
        let config = ServerConfig::new(
            options.version,
            heartbeat,
            options.web_path.as_deref(),
            &options.allowed_origins,
            options.transfer_profile,
            AdmissionSettings {
                policy: options.client_policy,
                request_timeout: options.connect_request_timeout,
                max_passive: options.max_passive_clients,
            },
            tls,
        )
        .map_err(|error| ServerError::new(error.to_string()))?;
        let server = CoreServer::new(config);
        let signals = server.get_signals_manager();

        Ok(Self {
            inner: Arc::new(ServerInner {
                server: RwLock::new(server),
                signals,
                callbacks: CallbackRegistry::new(),
                names: Mutex::new(
                    [
                        (ON_CONNECT_ID, "server event on_connect", false),
                        (ON_DISCONNECT_ID, "server event on_disconnect", false),
                        (CLIENT_MESSAGE_ID, "server event on_client_message", true),
                        (
                            ON_CONNECT_REQUEST_ID,
                            "server event on_connect_request",
                            false,
                        ),
                    ]
                    .into_iter()
                    .map(|(id, name, text)| {
                        let describe = text.then_some(String::get_type as Describe);
                        let label = name.into();
                        (id, StateName { label, describe })
                    })
                    .collect(),
                ),
                workers: Mutex::new(Vec::new()),
                worker_exit: Mutex::new(None),
                worker_count: options.signal_workers.max(1),
                shutdown_timeout: options.shutdown_timeout,
            }),
        })
    }

    /// Freezes state registration and prepares the handshake description.
    ///
    /// Call this after constructing every state and before [`Self::start`]. A
    /// later attempt to register another state returns an error.
    pub fn finalize(&self) -> Result<()> {
        self.inner.server.write().finalize();
        Ok(())
    }

    /// Starts listening and launches callback workers.
    ///
    /// `ip_addr` selects the IPv4 interface; `None` binds only the loopback
    /// address `127.0.0.1`, so pass [`Ipv4Addr::UNSPECIFIED`] to accept clients
    /// from other machines. `token` optionally requires clients to authenticate during
    /// the handshake. Calling this while the server is running with the same
    /// settings succeeds without effect; port 0 also matches the port it was
    /// assigned (see [`Self::address`]). To change the address or token, call
    /// [`Self::stop`] first.
    ///
    /// The native server owns a dedicated thread and Tokio runtime; call this
    /// from synchronous application code rather than from code that requires
    /// server shutdown to run inside an existing async runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if the server was not finalized, is already running
    /// with a different address or token, the socket cannot be bound or
    /// configured, or its runtime/thread cannot be started.
    pub fn start(&self, port: u16, ip_addr: Option<Ipv4Addr>, token: Option<String>) -> Result<()> {
        let addr = SocketAddrV4::new(ip_addr.unwrap_or(Ipv4Addr::LOCALHOST), port);
        self.inner
            .server
            .read()
            .start(addr, token)
            .map_err(|error| ServerError::new(error.to_string()))?;
        self.start_signal_workers();
        Ok(())
    }

    /// Stops listening and disconnects all clients, active and passive.
    /// Waits for outstanding file writes and temporary file cleanup.
    pub fn stop(&self) {
        self.inner.server.read().stop();
    }

    /// Disconnects a client while leaving the server running.
    ///
    /// `None` disconnects the active client. `Some(client)` disconnects that
    /// client, active or passive, if it is still connected; a client that has
    /// left already, also one kept from before a [`Self::stop`], or one of
    /// another server, is ignored. The client normally reports
    /// `CloseReason::ClosedByServer`. If a passive client's frame is still
    /// being written, the server drops the connection without a close frame.
    /// The viewer then reports `CloseReason::ConnectionLost` and may reconnect
    /// automatically if configured to do so.
    pub fn disconnect_client(&self, client: Option<&ClientInfo>) {
        self.inner
            .server
            .read()
            .disconnect_client(client.map(ClientInfo::serial));
    }

    /// Returns the connected clients: the active client first, while
    /// [`Self::is_connected`] is `true`, then the passive clients in the
    /// order they joined.
    pub fn clients(&self) -> Vec<ClientInfo> {
        self.inner.server.read().clients()
    }

    /// The counters of the passive connections, or `None` when the server
    /// admits no passive client.
    #[cfg(any(all(test, feature = "client"), feature = "bench"))]
    pub(crate) fn passive_counts(
        &self,
    ) -> Option<crate::server_core::passive::stats::PassiveCounts> {
        self.inner.server.read().passive_counts()
    }

    /// Returns whether the server is listening.
    pub fn is_running(&self) -> bool {
        self.inner.server.read().is_running()
    }

    /// Returns whether the active client is connected. Passive clients do
    /// not count: with only passive clients this is `false`, and a set waits
    /// for nobody.
    pub fn is_connected(&self) -> bool {
        self.inner.server.read().is_connected()
    }

    /// Returns the address the server listens on, or `None` when it is not
    /// running.
    ///
    /// After starting on port 0, this reports the port the system assigned.
    pub fn address(&self) -> Option<SocketAddrV4> {
        self.inner.server.read().address()
    }

    /// Returns the SHA-256 fingerprint of the server's TLS certificate as 64
    /// lowercase hexadecimal digits, or `None` when TLS is off.
    ///
    /// It identifies the certificate, generated or supplied, and is known as
    /// soon as the server is created. Pass it to native clients as
    /// `Tls::Fingerprint` so they connect to this server only, and
    /// compare it with the SHA-256 fingerprint a browser shows for the
    /// certificate before accepting it.
    pub fn tls_fingerprint(&self) -> Option<String> {
        self.inner.server.read().tls_fingerprint()
    }

    /// Starts or reloads the root website on the state server port.
    ///
    /// Uses the directory from [`ServerOptions::web_path`] or the last
    /// successful start at `/`. See [`Self::start_web_at`] for routing and errors.
    pub fn start_web(&self) -> Result<()> {
        self.start_web_at("/", None)
    }

    /// Starts or reloads one static website on the state server port.
    ///
    /// `mount` is an absolute URL path such as `/` or `/docs/`. A trailing
    /// slash is optional. Mounts cannot contain empty, `.` or `..` segments,
    /// backslashes, whitespace, control characters, percent escapes, queries
    /// or fragments. The most specific active mount owns the whole
    /// subtree, including missing files (404). GET and HEAD requests for
    /// `/docs` redirect to `/docs/`, and paths ending in `/` serve `index.html`.
    /// WebSocket upgrades and `/egui-states/transfer/` take precedence.
    ///
    /// A relative directory is resolved now. `None` reuses this mount's
    /// configured path. Each call reads the directory into memory, skipping
    /// dotfiles and hidden directories and following symlinks except cycles.
    /// Each mount defaults to 128 MiB of file contents. To change its limit,
    /// use [`Self::start_web_at_with_limit`].
    ///
    /// May be called before [`Self::start`]. A successful change applies to
    /// new connections and survives server restarts. A browser fetching
    /// several files during a reload may see both versions. Static files are
    /// public to anyone who can reach the port, even with a WebSocket token.
    ///
    /// # Errors
    ///
    /// Fails for a malformed or reserved mount, a missing configuration,
    /// an unreadable directory or file, missing top-level `index.html`, excessive
    /// depth or size. A failure leaves the previous site and settings intact.
    pub fn start_web_at(&self, mount: &str, path: Option<&Path>) -> Result<()> {
        let web = self.inner.server.read().web();
        web.start(mount, path, None)
            .map_err(|e| ServerError::new(e.to_string()))
    }

    /// Like [`Self::start_web_at`], setting the total file size limit in bytes.
    /// A successful start remembers the limit for future reloads and restarts.
    pub fn start_web_at_with_limit(
        &self,
        mount: &str,
        path: Option<&Path>,
        max_size: u64,
    ) -> Result<()> {
        let web = self.inner.server.read().web();
        web.start(mount, path, Some(max_size))
            .map_err(|e| ServerError::new(e.to_string()))
    }

    /// Stops only the root website. See [`Self::stop_web_at`].
    pub fn stop_web(&self) {
        self.stop_web_at("/").expect("valid root mount");
    }

    /// Removes the mount from routing, retaining its path and size limit.
    /// Waits for any start or reload in progress on the same mount.
    /// Existing requests can finish. Other sites and the connected client
    /// are unaffected. An inactive mount is a no-op. Invalid mounts fail.
    pub fn stop_web_at(&self, mount: &str) -> Result<()> {
        let web = self.inner.server.read().web();
        web.stop(mount).map_err(|e| ServerError::new(e.to_string()))
    }

    /// Returns whether the root website is active, even while the server is stopped.
    pub fn is_web_running(&self) -> bool {
        self.is_web_running_at("/").expect("valid root mount")
    }

    /// Returns whether this exact mount is active, even while the server is
    /// stopped. Unknown mounts return `false`. Invalid mounts fail.
    pub fn is_web_running_at(&self, mount: &str) -> Result<bool> {
        self.inner
            .server
            .read()
            .web()
            .is_running(mount)
            .map_err(|e| ServerError::new(e.to_string()))
    }

    /// Returns the absolute root site directory, even while stopped.
    pub fn web_path(&self) -> Option<PathBuf> {
        self.web_path_at("/").expect("valid root mount")
    }

    /// Returns the configured absolute directory, even while stopped.
    /// Unknown mounts return `None`. Invalid mounts fail.
    pub fn web_path_at(&self, mount: &str) -> Result<Option<PathBuf>> {
        self.inner
            .server
            .read()
            .web()
            .path(mount)
            .map_err(|e| ServerError::new(e.to_string()))
    }

    /// Requests a client repaint.
    ///
    /// `None` requests an immediate repaint; `Some(seconds)` schedules it after
    /// the supplied delay. The request is a no-op when no client is connected.
    pub fn update(&self, duration: Option<f32>) -> Result<()> {
        self.inner
            .server
            .read()
            .update(duration)
            .map_err(|_| ServerError::new("failed to send update"))
    }

    /// Registers a callback receiving the client that connected, active or
    /// passive.
    ///
    /// The server queues this callback after queuing the active client's
    /// initial synchronization or as soon as it admits a passive client.
    /// A viewer's initial synchronization can start or even finish before
    /// a worker runs the callback. An uncached take sent here can be missed
    /// if the viewer has yet to synchronize that take state. Use stored
    /// state for information every new viewer needs.
    ///
    /// The connect and disconnect callbacks run one at a time, in the order
    /// the clients came and went, also with several callback workers, so a
    /// client's connect callback has returned before its
    /// [`Self::on_disconnect`] callback starts.
    ///
    /// One stream serves every client, so a callback that takes long holds
    /// up the connect and disconnect callbacks of all other clients: a slow
    /// connect callback of a passive client delays the disconnect callback
    /// of the active client, which is where an application stops work when
    /// the operator leaves. Keep these callbacks short, and hand long work to
    /// another thread.
    ///
    /// Retain the returned handle; dropping it unregisters the callback.
    #[track_caller]
    pub fn on_connect<R: CallbackResult>(
        &self,
        callback: impl Fn(ClientInfo) -> R + Send + Sync + 'static,
    ) -> CallbackHandle {
        self.add_client_callback(ON_CONNECT_ID, Location::caller(), callback)
    }

    /// Registers a callback receiving the client that disconnected, active or
    /// passive.
    ///
    /// It runs after the client's [`Self::on_connect`] callback has returned,
    /// and after every connect and disconnect callback of other clients that
    /// was queued before it, one at a time: a slow callback of any client
    /// delays it. Keep these callbacks short, and hand long work to another
    /// thread; see [`Self::on_connect`].
    ///
    /// Retain the returned handle; dropping it unregisters the callback.
    #[track_caller]
    pub fn on_disconnect<R: CallbackResult>(
        &self,
        callback: impl Fn(ClientInfo) -> R + Send + Sync + 'static,
    ) -> CallbackHandle {
        self.add_client_callback(ON_DISCONNECT_ID, Location::caller(), callback)
    }

    /// Registers `callback` for a server event that carries the client it is
    /// about.
    fn add_client_callback<R: CallbackResult>(
        &self,
        event_id: u64,
        location: &'static Location<'static>,
        callback: impl Fn(ClientInfo) -> R + Send + Sync + 'static,
    ) -> CallbackHandle {
        let signals = self.inner.signals.clone();
        self.add_raw_callback(event_id, location, move |_, _| {
            match client_of(&signals, event_id) {
                Some(client) => returned(callback(client)),
                None => Ok(()),
            }
        })
    }

    /// Registers the callback that decides whether a client may connect.
    ///
    /// The server asks it for every client that passed the handshake,
    /// passive ones included and whether or not other clients are
    /// connected, instead of applying
    /// [`ServerOptions::client_policy`](super::ServerOptions::client_policy);
    /// [`ConnectRequest::role`] is the role the client asks for. Returning
    /// `true` lets the client in, in that role: as the active client,
    /// replacing the active one, or as a passive client while
    /// [`ServerOptions::max_passive_clients`](super::ServerOptions::max_passive_clients)
    /// allows, otherwise it is refused as `CloseReason::Full`. `false`
    /// refuses it, and the client reports `CloseReason::Refused`.
    ///
    /// The callback runs on a signal worker and may block, for example to ask
    /// the user of the active client. Requests are decided one at a time;
    /// meanwhile the client waits and the connected clients are unaffected. A
    /// request not answered within
    /// [`ServerOptions::connect_request_timeout`](super::ServerOptions::connect_request_timeout)
    /// is refused, which is logged as an error, and its answer ignored; check
    /// [`ConnectRequest::is_pending`] to stop waiting early. While a callback
    /// blocks, the requests behind it wait and may run out of time without
    /// being asked about. A panicking callback refuses the client. If several
    /// callbacks are registered, the first to answer decides.
    ///
    /// Retain the returned handle; dropping it unregisters the callback and
    /// returns the decision to the client policy.
    #[track_caller]
    pub fn on_connect_request(
        &self,
        callback: impl Fn(&ConnectRequest) -> bool + Send + Sync + 'static,
    ) -> CallbackHandle {
        let signals = self.inner.signals.clone();
        self.add_raw_callback(ON_CONNECT_REQUEST_ID, Location::caller(), move |_, _| {
            let Some(request) = signals
                .attachment(ON_CONNECT_REQUEST_ID)
                .and_then(|attachment| attachment.downcast::<Request>().ok())
            else {
                return Ok(());
            };
            // A request that ended while it waited for this worker, because
            // its client left or its time ran out, is not asked about.
            if !request.is_pending() {
                return Ok(());
            }
            let decided = catch_unwind(AssertUnwindSafe(|| {
                callback(&ConnectRequest(request.clone()))
            }));
            match decided {
                Ok(accept) => request.answer(accept),
                Err(panic) => {
                    // Refuse at once, then let the worker report the panic.
                    request.answer(false);
                    std::panic::resume_unwind(panic);
                }
            }
            Ok(())
        })
    }

    /// Registers a callback for diagnostic text messages sent by a client;
    /// it receives the client and the text.
    ///
    /// A client reports its own errors this way, such as a value it could not
    /// send. Without a callback, the server logs each message as a warning
    /// that names the client's address and role, cut to 300 characters.
    /// At most 16 reports of one passive client, and 256 KiB of them, wait
    /// for the callback or the log, and at most 64 reports, and 1 MiB, of
    /// all passive clients together, including ones that left; later ones
    /// are dropped and counted. The active client's reports are not bounded.
    ///
    /// Retain the returned handle; dropping it unregisters the callback.
    #[track_caller]
    pub fn on_client_message<R: CallbackResult>(
        &self,
        callback: impl Fn(ClientInfo, String) -> R + Send + Sync + 'static,
    ) -> CallbackHandle {
        let signals = self.inner.signals.clone();
        self.add_callback_inner(
            CLIENT_MESSAGE_ID,
            Location::caller(),
            move |data, _previous| {
                let Some(client) = client_of(&signals, CLIENT_MESSAGE_ID) else {
                    return Ok(());
                };
                let text = deserialize_bytes::<String>(&data).map_err(CallbackFailure::Decode)?;
                returned(callback(client, text))
            },
            Argument::Value,
        )
    }

    /// Records what the state `id` is and how it describes its value, for
    /// the messages of its callbacks' failures.
    fn name_state(&self, id: u64, kind: &str, name: &str, describe: Option<Describe>) {
        self.inner.names.lock().insert(
            id,
            StateName {
                label: format!("{kind} {name}").into(),
                describe,
            },
        );
    }

    /// Registers `callback` for the decoded value of `value_id`. `location`
    /// is where the application connected it.
    pub(super) fn add_typed_callback<T, R>(
        &self,
        value_id: u64,
        location: &'static Location<'static>,
        callback: impl Fn(T) -> R + Send + Sync + 'static,
    ) -> CallbackHandle
    where
        T: for<'a> Deserialize<'a> + Send + 'static,
        R: CallbackResult,
    {
        self.add_callback_inner(
            value_id,
            location,
            move |data, _previous| {
                let value = deserialize_bytes::<T>(&data).map_err(CallbackFailure::Decode)?;
                returned(callback(value))
            },
            Argument::Value,
        )
    }

    /// Like [`Self::add_typed_callback`], but the callback also receives the value that
    /// was replaced. Both are decoded as `T`: a state carries one `type_id`, so the new
    /// and previous values always share a type.
    pub(super) fn add_typed_callback_previous<T, R>(
        &self,
        value_id: u64,
        location: &'static Location<'static>,
        callback: impl Fn(T, T) -> R + Send + Sync + 'static,
    ) -> CallbackHandle
    where
        T: for<'a> Deserialize<'a> + Send + 'static,
        R: CallbackResult,
    {
        self.add_callback_inner(
            value_id,
            location,
            move |data, previous| {
                let Some(previous) = previous else {
                    return Ok(());
                };
                let value = deserialize_bytes::<T>(&data).map_err(CallbackFailure::Decode)?;
                let previous =
                    deserialize_bytes::<T>(&previous).map_err(CallbackFailure::Decode)?;
                returned(callback(value, previous))
            },
            Argument::Pair,
        )
    }

    pub(super) fn add_raw_callback(
        &self,
        value_id: u64,
        location: &'static Location<'static>,
        callback: impl Fn(Bytes, Option<Bytes>) -> RawResult + Send + Sync + 'static,
    ) -> CallbackHandle {
        self.add_callback_inner(value_id, location, callback, Argument::None)
    }

    fn add_callback_inner(
        &self,
        value_id: u64,
        location: &'static Location<'static>,
        callback: impl Fn(Bytes, Option<Bytes>) -> RawResult + Send + Sync + 'static,
        argument: Argument,
    ) -> CallbackHandle {
        let callback_id = self.register_callback(value_id, location, callback, argument);
        CallbackHandle {
            server: Arc::downgrade(&self.inner),
            value_id,
            callback_id,
            cleanup: parking_lot::Mutex::new(None),
        }
    }

    /// Registers a callback that stays registered until the server is
    /// dropped. There is no handle: the callback must not own the server, or
    /// the server is never dropped.
    pub(super) fn add_lasting_callback(
        &self,
        value_id: u64,
        location: &'static Location<'static>,
        callback: impl Fn(Bytes, Option<Bytes>) -> RawResult + Send + Sync + 'static,
    ) {
        self.register_callback(value_id, location, callback, Argument::None);
    }

    fn register_callback(
        &self,
        value_id: u64,
        location: &'static Location<'static>,
        callback: impl Fn(Bytes, Option<Bytes>) -> RawResult + Send + Sync + 'static,
        argument: Argument,
    ) -> u64 {
        let state = self
            .inner
            .names
            .lock()
            .get(&value_id)
            .cloned()
            .unwrap_or_else(|| StateName {
                label: format!("state with id {value_id}").into(),
                describe: None,
            });
        self.inner.callbacks.add(
            &self.inner.signals,
            value_id,
            Arc::new(callback),
            state,
            location,
            argument,
        )
    }

    fn start_signal_workers(&self) {
        let mut workers = self.inner.workers.lock();
        if !workers.is_empty() {
            return;
        }

        let (exit_sender, exit_receiver) = mpsc::channel();
        for index in 0..self.inner.worker_count {
            let inner = Arc::downgrade(&self.inner);
            let signals = self.inner.signals.clone();
            let exit = exit_sender.clone();
            let worker = thread::Builder::new()
                .name(format!("egui_states_signal_worker_{index}"))
                .spawn(move || {
                    // Dropped when the worker returns, which is how `Drop`
                    // learns that every worker has finished.
                    let _exit = exit;
                    run_signal_worker(inner, signals)
                });
            match worker {
                Ok(worker) => workers.push(worker),
                Err(error) => self
                    .inner
                    .signals
                    .error(format_args!("failed to start signal worker: {error}")),
            }
        }
        // Only the workers may hold a sender, otherwise the channel never
        // disconnects and teardown always waits for the full timeout.
        drop(exit_sender);

        if !workers.is_empty() {
            *self.inner.worker_exit.lock() = Some(exit_receiver);
        }
    }

    pub(super) fn add_value<T>(
        &self,
        name: String,
        initial_value: T,
        queue: bool,
    ) -> Result<(u64, Arc<CoreValue>)>
    where
        T: Serialize + Typed,
    {
        let data = serialize_bytes(&initial_value)?;
        let type_id = T::get_type().get_hash();
        let mut server = self.inner.server.write();
        let id = server
            .add_value(&name, type_id, data, queue)
            .map_err(ServerError::new)?;
        self.name_state(id, "Value", &name, Some(T::get_type));
        let value = server.get_value(id).ok_or_else(|| {
            ServerError::new(format!("value not found after registration: {name}"))
        })?;
        Ok((id, value))
    }

    pub(super) fn add_value_take<T>(&self, name: String) -> Result<(u64, Arc<CoreValueTake>)>
    where
        T: Typed,
    {
        let type_id = T::get_type().get_hash();
        let mut server = self.inner.server.write();
        let id = server
            .add_value_take(&name, type_id)
            .map_err(ServerError::new)?;
        let value = server.get_value_take(id).ok_or_else(|| {
            ServerError::new(format!("value_take not found after registration: {name}"))
        })?;
        Ok((id, value))
    }

    pub(super) fn add_static<T>(
        &self,
        name: String,
        initial_value: T,
    ) -> Result<(u64, Arc<CoreStatic>)>
    where
        T: Serialize + Typed,
    {
        let data = serialize_bytes(&initial_value)?;
        let type_id = T::get_type().get_hash();
        let mut server = self.inner.server.write();
        let id = server
            .add_static(&name, type_id, data)
            .map_err(ServerError::new)?;
        let value = server.get_static(id).ok_or_else(|| {
            ServerError::new(format!("static not found after registration: {name}"))
        })?;
        Ok((id, value))
    }

    pub(super) fn add_signal<T>(&self, name: String, queue: bool) -> Result<(u64, Arc<CoreSignal>)>
    where
        T: Typed,
    {
        let type_id = T::get_type().get_hash();
        let mut server = self.inner.server.write();
        let id = server
            .add_signal(&name, type_id, queue)
            .map_err(ServerError::new)?;
        self.name_state(id, "Signal", &name, Some(T::get_type));
        let value = server.get_signal(id).ok_or_else(|| {
            ServerError::new(format!("signal not found after registration: {name}"))
        })?;
        Ok((id, value))
    }

    pub(super) fn add_request<Req, Resp>(&self, name: String) -> Result<(u64, Arc<CoreRequest>)>
    where
        Req: Typed,
        Resp: Typed,
    {
        let req_type = Req::get_type().get_hash();
        let resp_type = Resp::get_type().get_hash();
        let mut server = self.inner.server.write();
        let id = server
            .add_request(&name, req_type, resp_type)
            .map_err(ServerError::new)?;
        self.name_state(id, "Request", &name, Some(Req::get_type));
        let value = server.get_request(id).ok_or_else(|| {
            ServerError::new(format!("request not found after registration: {name}"))
        })?;
        Ok((id, value))
    }

    pub(super) fn add_query<Req, Resp>(
        &self,
        name: String,
        capacity: usize,
    ) -> Result<(u64, Arc<CoreQuery>)>
    where
        Req: Typed,
        Resp: Typed,
    {
        let question_type = Req::get_type().get_hash();
        let answer_type = Resp::get_type().get_hash();
        let mut server = self.inner.server.write();
        let id = server
            .add_query(&name, question_type, answer_type, capacity)
            .map_err(ServerError::new)?;
        let query = server.get_query(id).ok_or_else(|| {
            ServerError::new(format!("query not found after registration: {name}"))
        })?;
        Ok((id, query))
    }

    /// The signals of the server, which log its diagnostics.
    pub(super) fn signals(&self) -> CoreSignalsManager {
        self.inner.signals.clone()
    }

    pub(super) fn add_vec<T>(&self, name: String) -> Result<(u64, Arc<CoreVec>)>
    where
        T: Typed,
    {
        let type_id = T::get_type().get_hash();
        let mut server = self.inner.server.write();
        let id = server.add_vec(&name, type_id).map_err(ServerError::new)?;
        let value = server
            .get_vec(id)
            .ok_or_else(|| ServerError::new(format!("vec not found after registration: {name}")))?;
        Ok((id, value))
    }

    pub(super) fn add_map<K, V>(&self, name: String) -> Result<(u64, Arc<CoreMap>)>
    where
        K: Typed,
        V: Typed,
    {
        let type_id = ObjectType::map_hash(&K::get_type(), &V::get_type());
        let mut server = self.inner.server.write();
        let id = server.add_map(&name, type_id).map_err(ServerError::new)?;
        let value = server
            .get_map(id)
            .ok_or_else(|| ServerError::new(format!("map not found after registration: {name}")))?;
        Ok((id, value))
    }

    pub(super) fn add_image(
        &self,
        name: String,
        header_type: Option<u32>,
        low_priority: bool,
    ) -> Result<(u64, Arc<CoreImage>)> {
        let mut server = self.inner.server.write();
        let id = server
            .add_image(&name, header_type, low_priority)
            .map_err(ServerError::new)?;
        let value = server.get_image(id).ok_or_else(|| {
            ServerError::new(format!("image not found after registration: {name}"))
        })?;
        Ok((id, value))
    }

    pub(super) fn add_image_multi(
        &self,
        name: String,
        header_type: Option<u32>,
        low_priority: bool,
    ) -> Result<(u64, Arc<CoreImageMulti>)> {
        let mut server = self.inner.server.write();
        let id = server
            .add_image_multi(&name, header_type, low_priority)
            .map_err(ServerError::new)?;
        let value = server.get_image_multi(id).ok_or_else(|| {
            ServerError::new(format!("image_multi not found after registration: {name}"))
        })?;
        Ok((id, value))
    }

    pub(super) fn add_data<T>(
        &self,
        name: String,
        header_type: Option<u32>,
        low_priority: bool,
    ) -> Result<(u64, Arc<CoreData>)>
    where
        T: DataElement,
    {
        let mut server = self.inner.server.write();
        let id = server
            .add_data(&name, T::TYPE_ID, header_type, low_priority)
            .map_err(ServerError::new)?;
        let value = server.get_data(id).ok_or_else(|| {
            ServerError::new(format!("data not found after registration: {name}"))
        })?;
        Ok((id, value))
    }

    /// Registers a `Download` (`download`) or `Upload` endpoint; returns its
    /// id, the server's transfer engine and the signals its events go through.
    pub(super) fn add_transfer(
        &self,
        name: String,
        meta_type: u32,
        download: bool,
    ) -> Result<(
        u64,
        crate::file_transfer::engine::Engine,
        CoreSignalsManager,
    )> {
        let mut server = self.inner.server.write();
        let id = if download {
            server.add_download(&name, meta_type)
        } else {
            server.add_upload(&name, meta_type)
        }
        .map_err(ServerError::new)?;
        let kind = if download { "Download" } else { "Upload" };
        self.name_state(id, kind, &name, None);
        Ok((id, server.transfers().clone(), self.inner.signals.clone()))
    }

    pub(super) fn add_data_take<T>(
        &self,
        name: String,
        header_type: Option<u32>,
        low_priority: bool,
    ) -> Result<(u64, Arc<CoreDataTake>)>
    where
        T: DataElement,
    {
        let mut server = self.inner.server.write();
        let id = server
            .add_data_take(&name, T::TYPE_ID, header_type, low_priority)
            .map_err(ServerError::new)?;
        let value = server.get_data_take(id).ok_or_else(|| {
            ServerError::new(format!("data_take not found after registration: {name}"))
        })?;
        Ok((id, value))
    }

    pub(super) fn add_data_multi<T>(
        &self,
        name: String,
        header_type: Option<u32>,
        low_priority: bool,
    ) -> Result<(u64, Arc<CoreDataMulti>)>
    where
        T: DataElement,
    {
        let mut server = self.inner.server.write();
        let id = server
            .add_data_multi(&name, T::TYPE_ID, header_type, low_priority)
            .map_err(ServerError::new)?;
        let value = server.get_data_multi(id).ok_or_else(|| {
            ServerError::new(format!("data_multi not found after registration: {name}"))
        })?;
        Ok((id, value))
    }

    pub(super) fn add_data_multi_take<T>(
        &self,
        name: String,
        header_type: Option<u32>,
        low_priority: bool,
    ) -> Result<(u64, Arc<CoreDataMultiTake>)>
    where
        T: DataElement,
    {
        let mut server = self.inner.server.write();
        let id = server
            .add_data_multi_take(&name, T::TYPE_ID, header_type, low_priority)
            .map_err(ServerError::new)?;
        let value = server.get_data_multi_take(id).ok_or_else(|| {
            ServerError::new(format!(
                "data_multi_take not found after registration: {name}"
            ))
        })?;
        Ok((id, value))
    }

    pub(super) fn set_signal_to_queue(&self, id: u64) {
        self.inner.signals.set_to_queue(id);
    }

    pub(super) fn set_signal_to_single(&self, id: u64) {
        self.inner.signals.set_to_single(id);
    }

    /// Returns a link to this server that does not keep it alive.
    pub(super) fn downgrade(&self) -> WeakServer {
        WeakServer(Arc::downgrade(&self.inner))
    }
}

/// Non-owning link from a state handle back to its server.
///
/// State handles must not own the server. The server owns its callbacks, and a
/// callback routinely captures a state handle, for example to set another value
/// when this one changes. An owning link would form a cycle broken only by
/// dropping the [`CallbackHandle`], so a handle kept in a global or leaked would
/// keep the server listening after its last [`StateServer`] was dropped.
///
/// Once the server is gone these methods do nothing, and connecting returns an
/// inert handle: no callback can run without the server's workers anyway.
#[derive(Clone)]
pub(super) struct WeakServer(Weak<ServerInner>);

impl WeakServer {
    fn upgrade(&self) -> Option<StateServer> {
        self.0.upgrade().map(|inner| StateServer { inner })
    }

    pub(super) fn add_typed_callback<T, R>(
        &self,
        value_id: u64,
        location: &'static Location<'static>,
        callback: impl Fn(T) -> R + Send + Sync + 'static,
    ) -> CallbackHandle
    where
        T: for<'a> Deserialize<'a> + Send + 'static,
        R: CallbackResult,
    {
        match self.upgrade() {
            Some(server) => server.add_typed_callback(value_id, location, callback),
            None => CallbackHandle::detached(value_id),
        }
    }

    pub(super) fn add_typed_callback_previous<T, R>(
        &self,
        value_id: u64,
        location: &'static Location<'static>,
        callback: impl Fn(T, T) -> R + Send + Sync + 'static,
    ) -> CallbackHandle
    where
        T: for<'a> Deserialize<'a> + Send + 'static,
        R: CallbackResult,
    {
        match self.upgrade() {
            Some(server) => server.add_typed_callback_previous(value_id, location, callback),
            None => CallbackHandle::detached(value_id),
        }
    }

    pub(super) fn add_raw_callback(
        &self,
        value_id: u64,
        location: &'static Location<'static>,
        callback: impl Fn(Bytes, Option<Bytes>) -> RawResult + Send + Sync + 'static,
    ) -> CallbackHandle {
        match self.upgrade() {
            Some(server) => server.add_raw_callback(value_id, location, callback),
            None => CallbackHandle::detached(value_id),
        }
    }

    pub(super) fn set_signal_to_queue(&self, id: u64) {
        if let Some(server) = self.upgrade() {
            server.set_signal_to_queue(id);
        }
    }

    pub(super) fn set_signal_to_single(&self, id: u64) {
        if let Some(server) = self.upgrade() {
            server.set_signal_to_single(id);
        }
    }
}

fn run_signal_worker(inner: Weak<ServerInner>, signals: CoreSignalsManager) {
    let mut last_id = None;
    loop {
        // `take` matters: the id is released exactly once, on the claim that
        // follows its dispatch. Retrying with it still set would release a
        // claim another worker may have taken in the meantime, letting two
        // workers run callbacks for the same value concurrently.
        let Claim::Ready(value_id, data, previous) = signals.claim(last_id.take(), None) else {
            return;
        };
        last_id = Some(value_id);

        let Some(server) = inner.upgrade() else {
            return;
        };
        let callbacks = server.callbacks.get(value_id);
        drop(server);

        for entry in callbacks.iter() {
            let (value, replaced) = (data.clone(), previous.clone());
            let result = catch_unwind(AssertUnwindSafe(|| (entry.callback)(value, replaced)));
            if !matches!(result, Ok(Ok(()))) {
                report_failure(&signals, entry, &data, previous.as_deref(), result);
            }
        }
    }
}

/// Logs the failure of a callback.
///
/// Nothing may unwind out of here: the worker still holds the claim of the
/// state, so ending it would stop the later callbacks of that state. A logger
/// that panics, as one that prints to a closed stdout does, gets the message
/// written to stderr instead.
#[cold]
fn report_failure(
    signals: &CoreSignalsManager,
    entry: &CallbackEntry,
    data: &[u8],
    previous: Option<&[u8]>,
    result: std::thread::Result<RawResult>,
) {
    let (state, location) = (&entry.state.label, entry.location);
    // Read only when the message is written, so a failure nobody logs does
    // not pay for it.
    let argument = std::fmt::from_fn(|f| match entry.argument_text(data, previous) {
        Some(text) => write!(f, " for {text}"),
        None => Ok(()),
    });
    let message = std::fmt::from_fn(|f| match &result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(CallbackFailure::Returned(error))) => write!(
            f,
            "Callback error in {state}: callback at {location} failed{argument}: {error}"
        ),
        Ok(Err(CallbackFailure::Decode(error))) => write!(
            f,
            "Callback error in {state}: its value could not be decoded: {error}"
        ),
        Err(payload) => write!(
            f,
            "Callback error in {state}: callback at {location} panicked{argument}: {}",
            panic_message(payload.as_ref())
        ),
    });
    if catch_unwind(AssertUnwindSafe(|| signals.error(&message))).is_err() {
        // Writing the message again may panic as well, if reading the value
        // did; then it is lost, but the worker goes on.
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _ = writeln!(std::io::stderr(), "egui_states: {message}");
        }));
    }
}

/// What a registered callback returns to its worker.
pub(super) type RawResult = std::result::Result<(), CallbackFailure>;

/// The client of the event `event_id` whose callbacks are running.
fn client_of(signals: &CoreSignalsManager, event_id: u64) -> Option<ClientInfo> {
    signals
        .attachment(event_id)
        .and_then(|attachment| attachment.downcast::<ClientInfo>().ok())
        .map(|client| (*client).clone())
}

/// What the application's callback returned, for its worker.
pub(super) fn returned(result: impl CallbackResult) -> RawResult {
    result.into_result().map_err(CallbackFailure::Returned)
}

/// The message a panic was raised with.
pub(super) fn panic_message(payload: &(dyn Any + Send)) -> &str {
    match payload.downcast_ref::<&'static str>() {
        Some(message) => message,
        None => payload
            .downcast_ref::<String>()
            .map_or("unknown panic payload", String::as_str),
    }
}

pub(super) fn serialize_bytes<T>(value: &T) -> Result<Bytes>
where
    T: Serialize,
{
    serialize::<T, 32>(value)
        .map(|data| data.into_bytes())
        .map_err(|_| ServerError::new("failed to serialize value"))
}

pub(super) fn deserialize_bytes<T>(data: &[u8]) -> Result<T>
where
    T: for<'a> Deserialize<'a>,
{
    let (value, used) = deserialize_value::<T>(data)
        .map_err(|_| ServerError::new("failed to deserialize value"))?;
    if used != data.len() {
        return Err(ServerError::new(
            "deserialized value did not consume all bytes",
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    #[cfg(feature = "client")]
    use std::thread;
    use std::time::Duration;

    use super::*;

    #[cfg(feature = "client")]
    struct ClientTestState {
        value: crate::Value<i32>,
    }

    #[cfg(feature = "client")]
    impl crate::State for ClientTestState {
        const NAME: &'static str = "ClientTestState";

        fn new(c: &mut impl crate::StatesCreator) -> Self {
            Self {
                value: c.value("value", 0),
            }
        }
    }

    #[test]
    fn start_while_running_accepts_only_the_active_settings() {
        let server = StateServer::new().unwrap();
        server.finalize().unwrap();
        assert_eq!(server.address(), None);

        let token = Some("secret-token".to_string());
        let localhost = Some(Ipv4Addr::LOCALHOST);
        server.start(0, localhost, token.clone()).unwrap();
        let address = server.address().unwrap();
        assert_eq!(*address.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(address.port(), 0);

        // The requested port 0 and the assigned port both match.
        server.start(0, localhost, token.clone()).unwrap();
        server
            .start(address.port(), localhost, token.clone())
            .unwrap();

        let other_port = address.port().wrapping_add(1).max(1);
        let error = server
            .start(other_port, localhost, token.clone())
            .unwrap_err();
        assert!(error.message().contains("already running on"), "{error}");
        // No address means loopback, which is the address in use.
        server.start(address.port(), None, token.clone()).unwrap();
        let error = server
            .start(address.port(), Some(Ipv4Addr::UNSPECIFIED), token.clone())
            .unwrap_err();
        assert!(error.message().contains("already running on"), "{error}");
        for other_token in [None, Some("other-token".to_string())] {
            let error = server.start(0, localhost, other_token).unwrap_err();
            assert!(error.message().contains("different token"), "{error}");
            assert!(!error.message().contains("secret-token"), "{error}");
            assert!(!error.message().contains("other-token"), "{error}");
        }
        assert!(server.is_running());
        assert_eq!(server.address(), Some(address));

        server.stop();
        assert!(!server.is_running());
        assert_eq!(server.address(), None);
        server.start(0, None, None).unwrap();
        assert_eq!(*server.address().unwrap().ip(), Ipv4Addr::LOCALHOST);
        server.stop();
    }

    #[test]
    fn invalid_heartbeat_options_are_rejected() {
        let mut options = ServerOptions::new();
        options.heartbeat_timeout = Some(Duration::ZERO);
        let Err(error) = StateServer::with_options(options) else {
            panic!("a zero heartbeat timeout was accepted");
        };
        assert!(error.message().contains("heartbeat"), "{error}");

        let mut options = ServerOptions::new();
        options.heartbeat_timeout = None;
        assert!(StateServer::with_options(options).is_ok());
    }

    #[test]
    fn a_query_capacity_of_zero_is_rejected() {
        let server = StateServer::new().unwrap();
        let Err(error) = crate::server::Query::<String, bool>::new(&server, "root.query", 0) else {
            panic!("a query capacity of 0 was accepted");
        };
        assert!(
            error.message().contains("root.query") && error.message().contains("at least 1"),
            "{error}"
        );
        // The name stays free.
        assert!(crate::server::Query::<String, bool>::new(&server, "root.query", 1).is_ok());
    }

    #[test]
    fn callback_handle_unregisters_on_drop() {
        let server = StateServer::new().unwrap();
        let (id, signal) = server
            .add_signal::<u32>("root.signal".to_string(), false)
            .unwrap();

        let handle = server.add_raw_callback(id, Location::caller(), |_, _| Ok(()));
        assert_eq!(server.inner.callbacks.get(id).len(), 1);

        drop(handle);
        assert!(server.inner.callbacks.get(id).is_empty());

        signal.set(serialize_bytes(&42_u32).unwrap());
        assert!(server.inner.signals.try_claim(None).is_none());
    }

    /// The server owns its callbacks, and a callback routinely captures a state
    /// handle, for example to set another value. If state handles owned the
    /// server, that would be a cycle broken only by dropping the
    /// `CallbackHandle`, so a handle kept in a global or leaked would keep the
    /// server listening forever.
    #[test]
    fn callbacks_capturing_state_handles_do_not_keep_server_alive() {
        use crate::server::{Signal, Value};

        let server = StateServer::new().unwrap();
        let source = Value::new(&server, "root.source", 0_i32, false).unwrap();
        let target = Value::new(&server, "root.target", 0_i32, false).unwrap();
        let signal = Signal::<i32>::new(&server, "root.signal", false).unwrap();
        let empty = Signal::<()>::new(&server, "root.empty", false).unwrap();

        let handles = vec![
            source.connect({
                let target = target.clone();
                move |value| {
                    let _ = target.set(value);
                }
            }),
            source.connect_previous({
                let target = target.clone();
                move |value, _| {
                    let _ = target.set(value);
                }
            }),
            signal.connect({
                let signal = signal.clone();
                move |value| {
                    let _ = signal.emit(value);
                }
            }),
            empty.connect({
                let empty = empty.clone();
                move |()| {
                    let _ = empty.emit(());
                }
            }),
        ];
        let inner = Arc::downgrade(&server.inner);

        drop((server, source, target, signal, empty));
        std::mem::forget(handles);

        assert!(
            inner.upgrade().is_none(),
            "callbacks capturing state handles kept the server alive"
        );
    }

    /// A server that admits passive clients frees its states when it is
    /// dropped, started or not, and a state handle kept alive keeps only
    /// its own state.
    #[test]
    fn a_dropped_multi_client_server_frees_its_states() {
        use crate::server::{Data, Value};

        for started in [false, true] {
            let mut options = ServerOptions::new();
            options.max_passive_clients = 2;
            let server = StateServer::with_options(options).unwrap();
            let value = Value::new(&server, "root.value", 0_i32, false).unwrap();
            let data = Data::<u8>::new(&server, "root.data", false).unwrap();
            server.finalize().unwrap();
            if started {
                server.start(0, None, None).unwrap();
                value.set(1).unwrap();
                server.stop();
            }
            let value_core = Arc::downgrade(&value.inner);
            let data_core = Arc::downgrade(&data.inner);

            drop((server, value));
            assert!(
                value_core.upgrade().is_none(),
                "a state outlived its server (started: {started})"
            );
            assert!(data_core.upgrade().is_some());
            drop(data);
            assert!(data_core.upgrade().is_none());
        }
    }

    /// State handles may outlive the server. Dropping its last owner still
    /// stops it, and connecting afterwards yields an inert handle.
    #[test]
    fn state_handles_outliving_the_server_do_not_keep_it_alive() {
        use crate::server::{Signal, Value};

        let server = StateServer::new().unwrap();
        let value = Value::new(&server, "root.value", 1_i32, false).unwrap();
        let signal = Signal::<i32>::new(&server, "root.signal", false).unwrap();
        let empty = Signal::<()>::new(&server, "root.empty", false).unwrap();
        let inner = Arc::downgrade(&server.inner);

        drop(server);
        assert!(
            inner.upgrade().is_none(),
            "state handles kept the server alive"
        );

        let handles = [
            value.connect(|_| {}),
            value.connect_previous(|_, _| {}),
            signal.connect(|_| {}),
            empty.connect(|()| {}),
        ];
        for handle in &handles {
            handle.disconnect();
        }
        value.signal_set_to_queue();
        value.signal_set_to_single();
        signal.signal_set_to_queue();
        signal.signal_set_to_single();

        // The state itself stays usable locally, like every other handle.
        value.set(2).unwrap();
        assert_eq!(value.get().unwrap(), 2);
    }

    /// Without workers nothing drains signaled changes, so a state that
    /// outlives the server must stop queueing them, even while a callback
    /// handle that can no longer reach the server keeps its callback connected.
    #[test]
    fn signals_emitted_after_the_server_is_dropped_are_not_queued() {
        use crate::server::{Signal, Value};

        let server = StateServer::new().unwrap();
        let value = Value::new(&server, "root.value", 0_i32, true).unwrap();
        let signal = Signal::<i32>::new(&server, "root.signal", true).unwrap();
        let handles = [value.connect_previous(|_, _| {}), signal.connect(|_| {})];
        let signals = server.inner.signals.clone();

        // Left pending: workers are never started.
        value.set_signal(1).unwrap();
        signal.emit(1).unwrap();
        drop(server);

        for index in 0..3 {
            value.set_signal(index).unwrap();
            signal.emit(index).unwrap();
        }
        assert!(
            signals.try_claim(None).is_none(),
            "changes were queued for a server that is gone"
        );
        drop(handles);
    }

    #[test]
    fn unfinalized_start_fails_without_spawning_signal_workers() {
        let server = StateServer::new().unwrap();

        let error = server.start(0, None, None).unwrap_err();
        assert!(error.message().contains("not been finalized"), "{error}");
        assert!(server.inner.workers.lock().is_empty());
    }

    #[test]
    fn bind_errors_are_reported_and_start_can_be_retried() {
        // In its own process: a test running alongside could bind the port
        // between the drop of the listener and the retry.
        if crate::test_support::isolated() {
            return;
        }
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = StateServer::new().unwrap();
        server.finalize().unwrap();

        let error = server
            .start(port, Some(Ipv4Addr::LOCALHOST), None)
            .unwrap_err();
        assert!(error.message().contains("binding failed"));
        assert!(!server.is_running());
        assert!(server.inner.workers.lock().is_empty());

        drop(listener);
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
        assert!(server.is_running());
        server.stop();
    }

    #[test]
    fn running_server_stops_when_dropped() {
        if crate::test_support::isolated() {
            return;
        }
        let server = StateServer::new().unwrap();
        server.finalize().unwrap();
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
        drop(server);
        let _released = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .expect("dropping the last server handle must release its listener");
    }

    #[cfg(feature = "client")]
    #[test]
    fn rust_client_and_server_exchange_values() {
        if crate::test_support::isolated() {
            return;
        }
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let server = StateServer::new().unwrap();
        let server_value = crate::server::Value::new(&server, "root.value", 0_i32, false).unwrap();
        server.finalize().unwrap();
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();

        let (client_state, client) =
            crate::ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        let mut connected = false;
        for _ in 0..200 {
            client.connect();
            if server.is_connected() {
                connected = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(connected, "Rust client did not connect to the Rust server");

        server_value.set(123).unwrap();
        for _ in 0..100 {
            if client_state.value.get() == 123 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(client_state.value.get(), 123);

        let (sender, receiver) = mpsc::sync_channel(1);
        let handle = server_value.connect(move |value| sender.send(value).unwrap());
        client_state.value.set_signal(456);
        assert_eq!(receiver.recv_timeout(Duration::from_secs(1)).unwrap(), 456);
        assert_eq!(server_value.get().unwrap(), 456);

        drop(handle);
        client.disconnect();
        server.stop();
    }

    #[cfg(all(feature = "client", target_os = "linux"))]
    #[test]
    fn dropping_the_last_client_handle_stops_the_client() {
        use crate::test_support::client_thread_count;

        if crate::test_support::isolated() {
            return;
        }
        fn wait(label: &str, mut condition: impl FnMut() -> bool) {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !condition() {
                assert!(std::time::Instant::now() < deadline, "timed out: {label}");
                thread::sleep(Duration::from_millis(5));
            }
        }

        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let server = StateServer::new().unwrap();
        let server_value = crate::server::Value::new(&server, "root.value", 0_i32, false).unwrap();
        server.finalize().unwrap();
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
        assert_eq!(client_thread_count(), 0);

        // A client that never connected stops as well.
        let (_, idle) =
            crate::ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        wait("idle client threads", || client_thread_count() == 3);
        drop(idle);
        wait("idle client shutdown", || client_thread_count() == 0);

        let (client_state, client) =
            crate::ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        let clone = client.clone();
        wait("connection", || {
            client.connect();
            server.is_connected()
        });
        server_value.set(5).unwrap();
        wait("synchronization", || client_state.value.get() == 5);

        // Another clone keeps the client running.
        drop(client);
        server_value.set(6).unwrap();
        wait("synchronization after dropping a clone", || {
            client_state.value.get() == 6
        });
        assert!(server.is_connected());

        drop(clone);
        wait("server sees the disconnect", || !server.is_connected());
        wait("client shutdown", || client_thread_count() == 0);
        // The state tree outlives the client and keeps its last value.
        assert_eq!(client_state.value.get(), 6);
        server.stop();
    }

    #[cfg(feature = "client")]
    #[test]
    fn stopped_server_restarts_with_new_port_and_token() {
        if crate::test_support::isolated() {
            return;
        }
        let first_listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let second_listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let first_port = first_listener.local_addr().unwrap().port();
        let second_port = second_listener.local_addr().unwrap().port();
        drop(first_listener);
        drop(second_listener);

        let mut options = ServerOptions::new();
        options.version = Some(17);
        let server = StateServer::with_options(options).unwrap();
        let server_value = crate::server::Value::new(&server, "root.value", 7_i32, false).unwrap();
        server.finalize().unwrap();

        server
            .start(
                first_port,
                Some(Ipv4Addr::LOCALHOST),
                Some("first-token".to_string()),
            )
            .unwrap();
        let (first_state, first_client) =
            crate::ClientBuilder::<ClientTestState>::new(egui::Context::default(), first_port)
                .version(17)
                .token("first-token".to_string())
                .build();
        for _ in 0..200 {
            first_client.connect();
            if server.is_connected() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(server.is_connected(), "first client did not connect");
        server_value.set(41).unwrap();
        first_client.disconnect();
        server.stop();
        drop(first_state);
        drop(first_client);

        server
            .start(
                second_port,
                Some(Ipv4Addr::LOCALHOST),
                Some("second-token".to_string()),
            )
            .unwrap();
        let (second_state, second_client) =
            crate::ClientBuilder::<ClientTestState>::new(egui::Context::default(), second_port)
                .version(17)
                .token("second-token".to_string())
                .build();
        for _ in 0..200 {
            second_client.connect();
            if server.is_connected() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(server.is_connected(), "second client did not connect");
        for _ in 0..100 {
            if second_state.value.get() == 41 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(second_state.value.get(), 41);

        second_client.disconnect();
        server.stop();
    }

    #[test]
    fn signal_workers_dispatch_callbacks() {
        let mut options = ServerOptions::new();
        options.signal_workers = 3;
        let server = StateServer::with_options(options).unwrap();
        let (id, signal) = server
            .add_signal::<u32>("root.signal".to_string(), false)
            .unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        let handle = server.add_typed_callback(id, Location::caller(), move |value: u32| {
            sender.send(value).unwrap();
        });

        server.start_signal_workers();
        signal.set(serialize_bytes(&7_u32).unwrap());

        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            7_u32
        );

        drop(handle);
        drop(server);
    }

    #[test]
    fn connect_previous_receives_the_replaced_value() {
        let mut options = ServerOptions::new();
        options.signal_workers = 1;
        let server = StateServer::with_options(options).unwrap();
        let value = crate::server::Value::new(&server, "root.value", 1_i32, true).unwrap();
        let (sender, receiver) = mpsc::sync_channel(4);
        let handle = value.connect_previous(move |new: i32, previous: i32| {
            sender.send((new, previous)).unwrap();
        });

        server.start_signal_workers();
        // The initial value seeds the chain, so the first change already has a previous.
        value.set_signal(2).unwrap();
        value.set_signal(3).unwrap();

        let mut seen = Vec::new();
        while seen.len() < 2 {
            match receiver.recv_timeout(Duration::from_secs(1)) {
                Ok(pair) => seen.push(pair),
                Err(_) => break,
            }
        }

        // Queue mode, so both changes are delivered and the chain is contiguous.
        assert_eq!(seen, vec![(2, 1), (3, 2)]);

        drop(handle);
        drop(server);
    }

    /// A plain `connect` must not start carrying the previous value, and a
    /// `connect_previous` alongside it must still get one.
    #[test]
    fn plain_and_previous_callbacks_coexist_on_one_value() {
        let mut options = ServerOptions::new();
        options.signal_workers = 1;
        let server = StateServer::with_options(options).unwrap();
        let value = crate::server::Value::new(&server, "root.value", 1_i32, false).unwrap();

        let (plain_sender, plain_receiver) = mpsc::sync_channel(1);
        let plain = value.connect(move |new: i32| plain_sender.send(new).unwrap());
        let (pair_sender, pair_receiver) = mpsc::sync_channel(1);
        let with_previous = value.connect_previous(move |new: i32, previous: i32| {
            pair_sender.send((new, previous)).unwrap();
        });

        server.start_signal_workers();
        value.set_signal(2).unwrap();

        assert_eq!(plain_receiver.recv_timeout(Duration::from_secs(1)), Ok(2));
        assert_eq!(
            pair_receiver.recv_timeout(Duration::from_secs(1)),
            Ok((2, 1))
        );

        drop(plain);
        drop(with_previous);
        drop(server);
    }

    /// `run_signal_worker` snapshots callbacks only after the claim has decided whether
    /// to carry a previous value, so a callback registered in between is handed a change
    /// without one. It must skip that change quietly instead of reporting an error: it
    /// was not connected when the change was claimed.
    #[test]
    fn a_previous_callback_skips_a_change_that_carries_no_previous() {
        let server = StateServer::new().unwrap();
        let (id, _value) = server
            .add_value("root.value".to_string(), 1_i32, false)
            .unwrap();
        let fired = Arc::new(AtomicBool::new(false));
        let flag = fired.clone();
        let handle =
            server.add_typed_callback_previous(id, Location::caller(), move |_: i32, _: i32| {
                flag.store(true, Ordering::Relaxed);
            });
        let entry = server.inner.callbacks.get(id)[0].clone();

        // Exactly what the worker passes for a change claimed before registration.
        assert!(
            (entry.callback)(serialize_bytes(&2_i32).unwrap(), None).is_ok(),
            "a missing previous value is not an error"
        );
        assert!(!fired.load(Ordering::Relaxed));

        // The same callback still fires for a change that does carry one.
        assert!(
            (entry.callback)(
                serialize_bytes(&2_i32).unwrap(),
                Some(serialize_bytes(&1_i32).unwrap()),
            )
            .is_ok()
        );
        assert!(fired.load(Ordering::Relaxed));

        drop(handle);
    }

    /// Dropping the only previous-value callback has to clear the registration flag,
    /// otherwise the previous value keeps being carried for nobody.
    #[test]
    fn dropping_the_last_previous_callback_stops_carrying_the_previous_value() {
        let server = StateServer::new().unwrap();
        let value = crate::server::Value::new(&server, "root.value", 1_i32, false).unwrap();

        let plain = value.connect(|_: i32| {});
        let with_previous = value.connect_previous(|_: i32, _: i32| {});
        value.set_signal(2).unwrap();
        let (id, _, previous) = server.inner.signals.try_claim(None).unwrap();
        assert_eq!(previous, Some(serialize_bytes(&1_i32).unwrap()));

        drop(with_previous);
        value.set_signal(3).unwrap();
        // `id` has to come back as `last_id`, otherwise it stays blocked and is skipped.
        let (_, _, previous) = server.inner.signals.try_claim(Some(id)).unwrap();
        assert_eq!(
            previous, None,
            "the previous value must not be delivered once nobody asks for it"
        );

        drop(plain);
    }

    #[test]
    fn drop_does_not_block_on_a_worker_stuck_in_a_callback() {
        if crate::test_support::isolated() {
            return;
        }
        let (release_sender, release_receiver) = mpsc::channel::<()>();
        let (entered_sender, entered_receiver) = mpsc::channel::<()>();

        let mut options = ServerOptions::new();
        options.signal_workers = 1;
        options.shutdown_timeout = Duration::from_millis(200);
        let server = StateServer::with_options(options).unwrap();
        let (id, signal) = server
            .add_signal::<u32>("root.signal".to_string(), false)
            .unwrap();

        let release_receiver = Mutex::new(release_receiver);
        let handle = server.add_raw_callback(id, Location::caller(), move |_, _| {
            entered_sender.send(()).unwrap();
            // Stands in for any callback that blocks: a socket, a mutex, or a
            // `ValueTake::set(.., blocking = true, ..)` awaiting a client ack.
            let _ = release_receiver.lock().recv();
            Ok(())
        });

        server.start_signal_workers();
        signal.set(serialize_bytes(&1_u32).unwrap());
        entered_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("callback should have been entered");

        // The worker cannot observe the closed signals until its callback
        // returns, so `drop` has to fall back to detaching it. Dropped on
        // another thread so a regression fails the test instead of hanging it.
        let (dropped_sender, dropped_receiver) = mpsc::channel::<()>();
        thread::spawn(move || {
            drop(handle);
            drop(signal);
            drop(server);
            let _ = dropped_sender.send(());
        });

        let dropped = dropped_receiver
            .recv_timeout(Duration::from_secs(5))
            .is_ok();
        // Let the callback return either way, so the detached worker exits.
        let _ = release_sender.send(());
        assert!(dropped, "drop blocked on a worker stuck in a callback");
    }

    #[test]
    fn drop_is_prompt_when_workers_are_idle() {
        if crate::test_support::isolated() {
            return;
        }
        let mut options = ServerOptions::new();
        options.signal_workers = 3;
        options.shutdown_timeout = Duration::from_secs(5);
        let server = StateServer::with_options(options).unwrap();
        server.start_signal_workers();

        // Idle workers observe the closed signals immediately, so teardown must
        // not wait out the timeout.
        let start = std::time::Instant::now();
        drop(server);

        assert!(
            start.elapsed() < Duration::from_secs(1),
            "idle workers should exit without waiting out the shutdown timeout"
        );
    }

    type Register = fn(&StateServer, &str) -> Result<()>;

    /// One registration per state kind, all sharing the server's id namespace.
    fn registrations() -> [(&'static str, Register); 12] {
        use crate::server as s;
        [
            ("Value", |sv, n| {
                s::Value::new(sv, n, 0_i32, false).map(drop)
            }),
            ("Static", |sv, n| s::Static::new(sv, n, 0_i32).map(drop)),
            ("ValueTake", |sv, n| {
                s::ValueTake::<i32>::new(sv, n).map(drop)
            }),
            ("Signal", |sv, n| {
                s::Signal::<i32>::new(sv, n, false).map(drop)
            }),
            ("VecState", |sv, n| s::VecState::<i32>::new(sv, n).map(drop)),
            ("MapState", |sv, n| {
                s::MapState::<u8, i32>::new(sv, n).map(drop)
            }),
            ("Image", |sv, n| s::Image::<()>::new(sv, n, false).map(drop)),
            ("ImageMulti", |sv, n| {
                s::ImageMulti::<()>::new(sv, n, false).map(drop)
            }),
            ("Data", |sv, n| s::Data::<u8>::new(sv, n, false).map(drop)),
            ("DataMulti", |sv, n| {
                s::DataMulti::<u8>::new(sv, n, false).map(drop)
            }),
            ("DataTake", |sv, n| {
                s::DataTake::<u8>::new(sv, n, false).map(drop)
            }),
            ("DataMultiTake", |sv, n| {
                s::DataMultiTake::<u8>::new(sv, n, false).map(drop)
            }),
        ]
    }

    #[test]
    fn every_state_kind_is_rejected_after_finalize() {
        for (kind, register) in registrations() {
            let server = StateServer::new().unwrap();
            server.finalize().unwrap();
            let error = register(&server, "root.late").expect_err(kind);
            assert!(error.message().contains("finalized"), "{kind}: {error}");
        }
    }

    #[test]
    fn every_state_kind_rejects_a_name_used_by_any_kind() {
        for (first_kind, first) in registrations() {
            for (second_kind, second) in registrations() {
                let server = StateServer::new().unwrap();
                first(&server, "root.same").unwrap();
                let error = second(&server, "root.same")
                    .expect_err(&format!("{second_kind} reused the name of a {first_kind}"));
                assert!(error.message().contains("already exists"), "{error}");
            }
        }
    }

    /// Reserved ids 0-9 belong to the server's own events.
    #[test]
    fn a_state_never_receives_a_reserved_id() {
        let server = StateServer::new().unwrap();
        for index in 0..64 {
            let (id, _) = server
                .add_signal::<u32>(format!("root.signal_{index}"), false)
                .unwrap();
            assert!(id > 9, "root.signal_{index} got reserved id {id}");
        }
    }

    #[test]
    fn panicking_callbacks_do_not_stop_the_worker() {
        let mut options = ServerOptions::new();
        options.signal_workers = 1;
        let server = StateServer::with_options(options).unwrap();
        let (id, signal) = server
            .add_signal::<u32>("root.signal".to_string(), true)
            .unwrap();
        let (sender, receiver) = mpsc::channel();
        let _handle = server.add_typed_callback(id, Location::caller(), move |value: u32| {
            sender.send(value).unwrap();
            if value < 3 {
                panic!("callback failed");
            }
        });

        server.start_signal_workers();
        for value in 1..=3_u32 {
            signal.set(serialize_bytes(&value).unwrap());
        }
        let received: Vec<_> = (0..3)
            .map(|_| receiver.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_eq!(received, [1, 2, 3]);
    }

    /// A logger that panics while a failure is reported, as one that prints to
    /// a closed stdout does, does not end the worker. Otherwise the state would
    /// stay claimed and its later callbacks would never run.
    #[test]
    fn a_panicking_logger_does_not_stop_the_worker() {
        struct Panicking;

        impl log::Log for Panicking {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }

            fn log(&self, _: &log::Record) {
                panic!("stdout is closed");
            }

            fn flush(&self) {}
        }

        // No other test may install a logger in this process.
        if crate::test_support::isolated() {
            return;
        }
        log::set_logger(&Panicking).unwrap();
        log::set_max_level(log::LevelFilter::Error);
        let mut options = ServerOptions::new();
        options.signal_workers = 1;
        let server = StateServer::with_options(options).unwrap();
        let (id, signal) = server
            .add_signal::<u32>("root.signal".to_string(), true)
            .unwrap();
        let (sender, receiver) = mpsc::channel();
        let _handle = server.add_typed_callback(id, Location::caller(), move |value: u32| {
            sender.send(value).unwrap();
            match value {
                1 => Err(ServerError::new("callback failed")),
                2 => panic!("callback panicked"),
                _ => Ok(()),
            }
        });

        server.start_signal_workers();
        for value in 1..=3_u32 {
            signal.set(serialize_bytes(&value).unwrap());
        }
        let received: Vec<_> = (0..3)
            .map(|_| receiver.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_eq!(received, [1, 2, 3]);
    }

    /// A callback that fails is logged as an error that names its state, where
    /// it was connected and the value it received, whether it returned the
    /// error or panicked.
    #[cfg(feature = "client")]
    #[test]
    fn a_failing_callback_is_logged_with_its_state_and_location() {
        use crate::server::{Signal, Value};

        #[crate::typed]
        struct SampleInfo {
            mebibytes: u32,
            note: String,
        }

        if crate::test_support::isolated() {
            return;
        }
        let error = crate::test_support::server_logs(log::Level::Error);
        let mut options = ServerOptions::new();
        options.signal_workers = 1;
        let server = StateServer::with_options(options).unwrap();
        let signal = Signal::<u32>::new(&server, "root.commands.run", true).unwrap();
        let target = Value::new(&server, "root.target", 0_u32, false).unwrap();
        let returned_line = line!() + 1;
        let _returned = signal.connect(move |value: u32| {
            // The setter's error and one made here both end the callback.
            target.set(value)?;
            Err(format!("cannot run {value}"))?;
            Ok(())
        });
        let panicked_line = line!() + 1;
        let _panicked = signal.connect(|value: u32| -> () { panic!("bad value {value}") });
        // A callback that succeeds, by either return type, logs nothing.
        let _unit = signal.connect(|_| {});
        let _ok = signal.connect(|_| Ok(()));

        let info = SampleInfo {
            mebibytes: 0,
            note: String::new(),
        };
        let info = Value::new(&server, "root.sample.info", info, false).unwrap();
        let info_line = line!() + 1;
        let _info = info.connect(|_| Err("value is too large".into()));
        let count = Value::new(&server, "root.values.count", 2_u32, false).unwrap();
        let count_line = line!() + 1;
        let _count = count.connect_previous(|_, _| -> () { panic!("index out of bounds") });
        let stop = Signal::<()>::new(&server, "root.commands.stop", false).unwrap();
        let stop_line = line!() + 1;
        let _stop = stop.connect(|()| Err("not running".into()));

        server.start_signal_workers();
        let expect = |state: &str, line: u32, outcome: &str| {
            let message = error.recv_timeout(Duration::from_secs(5)).unwrap();
            // The location ends with the column of the `connect` call.
            let start = format!("Callback error in {state}: callback at {}:{line}:", file!());
            let column = message
                .strip_prefix(&start)
                .and_then(|rest| rest.strip_suffix(outcome));
            assert!(
                column.is_some_and(|column| column.parse::<u32>().is_ok()),
                "{message}"
            );
        };
        signal.emit(7).unwrap();
        let run = "Signal root.commands.run";
        expect(run, returned_line, " failed for 7: cannot run 7");
        expect(run, panicked_line, " panicked for 7: bad value 7");
        info.set_signal(SampleInfo {
            mebibytes: 3,
            note: "generated by the Rust server for this sample".into(),
        })
        .unwrap();
        expect(
            "Value root.sample.info",
            info_line,
            concat!(
                r#" failed for SampleInfo { mebibytes: 3, note: "generated by the Rust server for this sa…" }"#,
                ": value is too large"
            ),
        );
        count.set_signal(3).unwrap();
        let outcome = " panicked for (3, 2): index out of bounds";
        expect("Value root.values.count", count_line, outcome);
        // A callback that receives no value shows none.
        stop.emit(()).unwrap();
        expect(
            "Signal root.commands.stop",
            stop_line,
            " failed: not running",
        );
        assert!(error.recv_timeout(Duration::from_millis(100)).is_err());
    }

    /// The value of a failed callback is read for the message only when
    /// someone logs it.
    #[cfg(feature = "client")]
    #[test]
    fn a_failure_nobody_logs_does_not_read_the_value() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::server::Signal;
        use crate::typed::ObjectType;

        static DESCRIBED: AtomicUsize = AtomicUsize::new(0);

        #[derive(Serialize, Deserialize)]
        struct Counted(u32);

        unsafe impl crate::Typed for Counted {
            fn get_type() -> ObjectType {
                DESCRIBED.fetch_add(1, Ordering::SeqCst);
                ObjectType::U32
            }
        }

        // No logger is installed until this test installs one.
        if crate::test_support::isolated() {
            return;
        }
        let mut options = ServerOptions::new();
        options.signal_workers = 1;
        let server = StateServer::with_options(options).unwrap();
        let signal = Signal::<Counted>::new(&server, "root.counted", true).unwrap();
        let _failing = signal.connect(|_| Err("cannot count".into()));
        // Runs after the failure of the first is reported.
        let (done, ran) = std::sync::mpsc::channel();
        let _after = signal.connect(move |_| done.send(()).unwrap());
        server.start_signal_workers();

        let described = DESCRIBED.load(Ordering::SeqCst);
        signal.emit(Counted(1)).unwrap();
        ran.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(DESCRIBED.load(Ordering::SeqCst), described);

        let error = crate::test_support::server_logs(log::Level::Error);
        signal.emit(Counted(2)).unwrap();
        ran.recv_timeout(Duration::from_secs(5)).unwrap();
        let message = error.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            message.ends_with(" failed for 2: cannot count"),
            "{message}"
        );
        assert!(DESCRIBED.load(Ordering::SeqCst) > described);
    }

    /// Callbacks of one state run one at a time and in order, even when other
    /// workers are idle.
    #[test]
    fn callbacks_for_one_state_never_overlap_and_stay_ordered() {
        let mut options = ServerOptions::new();
        options.signal_workers = 3;
        let server = StateServer::with_options(options).unwrap();
        let value = crate::server::Value::new(&server, "root.value", 0_u32, true).unwrap();
        let running = Arc::new(AtomicBool::new(false));
        let overlapped = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (flag, overlap, record) = (running.clone(), overlapped.clone(), seen.clone());
        let _handle = value.connect(move |new: u32| {
            if flag.swap(true, Ordering::SeqCst) {
                overlap.store(true, Ordering::SeqCst);
            }
            thread::sleep(Duration::from_millis(1));
            record.lock().push(new);
            flag.store(false, Ordering::SeqCst);
        });

        server.start_signal_workers();
        for new in 1..=40 {
            value.set_signal(new).unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while seen.lock().len() < 40 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!overlapped.load(Ordering::SeqCst), "callbacks overlapped");
        assert_eq!(*seen.lock(), (1..=40).collect::<Vec<_>>());
    }

    #[test]
    fn deserialize_rejects_trailing_bytes() {
        let mut data = serialize_bytes(&12_u16).unwrap().to_vec();
        data.push(0);

        assert_eq!(
            deserialize_bytes::<u16>(&data).unwrap_err().message(),
            "deserialized value did not consume all bytes"
        );
    }

    #[test]
    fn tls_options_are_checked_when_the_server_is_created() {
        let server = StateServer::new().unwrap();
        assert_eq!(server.tls_fingerprint(), None);

        let mut options = ServerOptions::new();
        options.tls_cert = Some("cert.pem".into());
        let error = StateServer::with_options(options).err().unwrap();
        #[cfg(feature = "tls")]
        assert!(error.message().contains("require tls"), "{error}");
        #[cfg(not(feature = "tls"))]
        assert!(error.message().contains("not compiled in"), "{error}");

        let mut options = ServerOptions::new();
        options.tls = true;
        let created = StateServer::with_options(options);
        #[cfg(feature = "tls")]
        assert_eq!(
            created.unwrap().tls_fingerprint().map(|f| f.len()),
            Some(64)
        );
        #[cfg(not(feature = "tls"))]
        assert!(created.err().unwrap().message().contains("`tls` feature"));
    }
}

#[cfg(all(test, feature = "client"))]
mod wire_tests {
    use super::*;
    use crate::protocol::{ClientHeader, Role, ServerHeader, handshake_frame};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    /// Sends `header` as a client's first message, followed by the role it
    /// asks for, as a client sends its handshake.
    async fn peer(port: u16, header: ClientHeader, valid: bool) {
        let stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let (mut ws, _) = tokio_tungstenite::client_async(format!("ws://127.0.0.1:{port}"), stream)
            .await
            .unwrap();
        let mut frame = postcard::to_stdvec(&header).unwrap();
        frame.extend(postcard::to_stdvec(&ClientHeader::Join(Role::Active, 0)).unwrap());
        ws.send(Message::Binary(frame.into())).await.unwrap();
        let response = ws.next().await;
        if valid {
            let Some(Ok(Message::Binary(mut bytes))) = response else {
                panic!("valid handshake did not synchronize");
            };
            let mut offset = 0;
            let mut before = Vec::new();
            let value = loop {
                if offset == bytes.len() {
                    let Some(Ok(Message::Binary(next))) = ws.next().await else {
                        panic!("valid handshake did not synchronize");
                    };
                    (bytes, offset) = (next, 0);
                }
                let (header, length) = ServerHeader::deserialize(&bytes[offset..]).unwrap();
                offset += length;
                if let ServerHeader::Value(_, _, length) = header {
                    let payload = &bytes[offset..offset + length as usize];
                    break postcard::from_bytes::<i32>(payload).unwrap();
                }
                before.push(header);
            };
            // The granted role, the transfer limits and the heartbeat timeout
            // come first, in the same frame or alone, and the state follows.
            assert!(
                matches!(
                    before[..],
                    [
                        ServerHeader::Role(Role::Active),
                        ServerHeader::TransferLimits(..),
                        ServerHeader::Heartbeat(_)
                    ]
                ),
                "non-default state missing from sync"
            );
            assert_eq!(value, 731);
            ws.close(None).await.unwrap();
        } else {
            assert!(
                !matches!(response, Some(Ok(Message::Binary(_)))),
                "rejected client received synchronization"
            );
        }
    }

    #[test]
    fn rejected_handshakes_recover_and_start_restart_preserve_credentials() {
        if crate::test_support::isolated() {
            return;
        }
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let server = StateServer::with_options(ServerOptions {
            version: Some(17),
            ..Default::default()
        })
        .unwrap();
        let _value = crate::server::Value::new(&server, "root.value", 731i32, false).unwrap();
        server.finalize().unwrap();
        server
            .start(port, Some(Ipv4Addr::LOCALHOST), Some("first".into()))
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        let good =
            || ClientHeader::Handshake(crate::PROTOCOL_VERSION, Some(17), Some("first".into()));
        runtime.block_on(async {
            for bad in [
                ClientHeader::Ack(1),
                ClientHeader::Handshake(0, Some(17), Some("first".into())),
                ClientHeader::Handshake(
                    crate::PROTOCOL_VERSION + 1,
                    Some(17),
                    Some("first".into()),
                ),
                ClientHeader::Handshake(crate::PROTOCOL_VERSION, None, Some("first".into())),
                ClientHeader::Handshake(crate::PROTOCOL_VERSION, Some(18), Some("first".into())),
                ClientHeader::Handshake(crate::PROTOCOL_VERSION, Some(17), None),
                ClientHeader::Handshake(crate::PROTOCOL_VERSION, Some(17), Some("wrong".into())),
            ] {
                peer(port, bad, false).await;
                peer(port, good(), true).await;
            }
            // A repeated start with other settings fails and keeps the original
            // address and token.
            let occupied = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            server
                .start(
                    occupied.local_addr().unwrap().port(),
                    Some(Ipv4Addr::LOCALHOST),
                    Some("first".into()),
                )
                .unwrap_err();
            server
                .start(port, Some(Ipv4Addr::LOCALHOST), Some("ignored".into()))
                .unwrap_err();
            peer(
                port,
                ClientHeader::Handshake(crate::PROTOCOL_VERSION, Some(17), Some("ignored".into())),
                false,
            )
            .await;
            peer(port, good(), true).await;
        });
        server.stop();
        server
            .start(port, Some(Ipv4Addr::LOCALHOST), Some("second".into()))
            .unwrap();
        runtime.block_on(async {
            peer(port, good(), false).await;
            peer(
                port,
                ClientHeader::Handshake(crate::PROTOCOL_VERSION, Some(17), Some("second".into())),
                true,
            )
            .await;
        });
        server.stop();
    }

    #[test]
    fn connection_message_and_disconnection_callbacks_follow_socket_events() {
        if crate::test_support::isolated() {
            return;
        }
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let server = StateServer::new().unwrap();
        server.finalize().unwrap();
        let (tx, rx) = mpsc::channel::<(&str, ClientInfo, String)>();
        let connect = tx.clone();
        let _on_connect = server.on_connect(move |client: ClientInfo| {
            connect.send(("connect", client, String::new())).unwrap();
        });
        let message = tx.clone();
        let _on_message = server.on_client_message(move |client, text| {
            message.send(("message", client, text)).unwrap();
        });
        let _on_disconnect = server.on_disconnect(move |client| {
            tx.send(("disconnect", client, String::new())).unwrap();
        });
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        runtime.block_on(async {
            let stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap();
            let (mut ws, _) =
                tokio_tungstenite::client_async(format!("ws://127.0.0.1:{port}"), stream)
                    .await
                    .unwrap();
            let handshake = handshake_frame(
                crate::PROTOCOL_VERSION,
                None,
                None,
                Role::Active,
                "a test peer",
            );
            ws.send(Message::Binary(handshake.into())).await.unwrap();
            assert!(matches!(ws.next().await, Some(Ok(Message::Binary(_)))));
            let (event, client, _) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(event, "connect");
            assert!(client.address().starts_with("127.0.0.1:"), "{client:?}");
            assert_eq!(client.role(), Role::Active);
            assert_eq!(client.description(), "a test peer");
            assert_eq!(server.clients(), std::slice::from_ref(&client));
            let payload = postcard::to_stdvec("client diagnostic 🦀").unwrap();
            let mut bytes =
                postcard::to_stdvec(&ClientHeader::Message(payload.len() as u32)).unwrap();
            bytes.extend(payload);
            ws.send(Message::Binary(bytes.into())).await.unwrap();
            let (event, sender, text) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!((event, text.as_str()), ("message", "client diagnostic 🦀"));
            assert_eq!(sender, client);
            ws.close(None).await.unwrap();
            let (event, left, _) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(event, "disconnect");
            assert_eq!(left, client);
            assert_eq!(left.description(), "a test peer");
        });
        assert!(rx.try_recv().is_err());
        server.stop();
    }
}

#[cfg(all(test, feature = "client"))]
mod connection_tests {
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::protocol::close;
    use crate::protocol::{
        ClientHeader, Role, ServerHeader, VALUE_MAX_SIZE, handshake_frame, serialize,
    };
    use crate::{ClientBuilder, CloseReason, ConnectionState, Reconnect};
    use tokio_tungstenite::tungstenite::{self, Message};

    struct ClientTestState {
        value: crate::Value<i32>,
    }

    impl crate::State for ClientTestState {
        const NAME: &'static str = "ClientTestState";

        fn new(c: &mut impl crate::StatesCreator) -> Self {
            Self {
                value: c.value("value", 0),
            }
        }
    }

    struct CollectionTestState {
        items: crate::VecState<String>,
        entries: crate::MapState<u32, String>,
    }

    impl crate::State for CollectionTestState {
        const NAME: &'static str = "CollectionTestState";

        fn new(c: &mut impl crate::StatesCreator) -> Self {
            Self {
                items: c.vec("items"),
                entries: c.map("entries"),
            }
        }
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn wait(label: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out: {label}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// A server with one `i32` value, started on a free port.
    fn server(
        options: ServerOptions,
        token: Option<&str>,
    ) -> (StateServer, crate::server::Value<i32>, u16) {
        server_on(options, token, free_port())
    }

    /// A server with one `i32` value, started on `port`.
    fn server_on(
        options: ServerOptions,
        token: Option<&str>,
        port: u16,
    ) -> (StateServer, crate::server::Value<i32>, u16) {
        let server = StateServer::with_options(options).unwrap();
        let value = crate::server::Value::new(&server, "root.value", 731_i32, false).unwrap();
        server.finalize().unwrap();
        server
            .start(port, Some(Ipv4Addr::LOCALHOST), token.map(str::to_owned))
            .unwrap();
        (server, value, port)
    }

    enum Event {
        Frame(Vec<(ServerHeader, Vec<u8>)>),
        /// The connection ended, with the server's close code if it sent one.
        Closed(Option<u16>),
        Silent,
    }

    /// Splits a server frame into its messages and their payloads.
    fn messages(bytes: &[u8]) -> Vec<(ServerHeader, Vec<u8>)> {
        let mut rest = bytes;
        let mut messages = Vec::new();
        while !rest.is_empty() {
            let (header, size) = ServerHeader::deserialize(rest).unwrap();
            let payload = match &header {
                ServerHeader::Value(.., length) | ServerHeader::Static(.., length) => {
                    *length as usize
                }
                ServerHeader::ValueVec(.., length)
                | ServerHeader::RequestDone(.., length)
                | ServerHeader::RequestFailed(.., length)
                | ServerHeader::Query(.., length) => *length as usize,
                ServerHeader::Update(_)
                | ServerHeader::QueryWithdraw(..)
                | ServerHeader::TransferLimits(..)
                | ServerHeader::Heartbeat(_)
                | ServerHeader::KeepAlive
                | ServerHeader::Role(_) => 0,
                _ => panic!("unexpected message kind in a connection test"),
            };
            messages.push((header, rest[size..size + payload].to_vec()));
            rest = &rest[size + payload..];
        }
        messages
    }

    /// A raw synchronous WebSocket peer speaking the client protocol.
    struct Peer(tungstenite::WebSocket<TcpStream>);

    impl Peer {
        fn connect(port: u16, token: Option<&str>) -> Self {
            let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            let (socket, _) =
                tungstenite::client(format!("ws://127.0.0.1:{port}"), stream).unwrap();
            socket
                .get_ref()
                .set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            let mut peer = Self(socket);
            let token = token.map(str::to_owned);
            let handshake = handshake_frame(crate::PROTOCOL_VERSION, None, token, Role::Active, "");
            peer.0.send(Message::Binary(handshake.into())).unwrap();
            peer
        }

        fn send(&mut self, header: ClientHeader, payload: &[u8]) {
            let mut bytes = postcard::to_stdvec(&header).unwrap();
            bytes.extend(payload);
            self.0.send(Message::Binary(bytes.into())).unwrap();
        }

        fn next(&mut self, within: Duration) -> Event {
            let deadline = Instant::now() + within;
            loop {
                match self.0.read() {
                    Ok(Message::Binary(bytes)) => return Event::Frame(messages(&bytes)),
                    Ok(Message::Close(frame)) => {
                        return Event::Closed(frame.map(|frame| frame.code.into()));
                    }
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(error))
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        if Instant::now() >= deadline {
                            return Event::Silent;
                        }
                    }
                    Err(_) => return Event::Closed(None),
                }
            }
        }

        /// Reads frames until one holds a message matching `found`.
        fn wait_for(&mut self, label: &str, mut found: impl FnMut(&ServerHeader, &[u8]) -> bool) {
            loop {
                match self.next(Duration::from_secs(5)) {
                    Event::Frame(messages) => {
                        if messages
                            .iter()
                            .any(|(header, payload)| found(header, payload))
                        {
                            return;
                        }
                    }
                    Event::Closed(_) => panic!("{label}: connection closed"),
                    Event::Silent => panic!("{label}: no message within 5s"),
                }
            }
        }

        fn wait_for_value(&mut self, expected: i32) {
            self.wait_for(&format!("value {expected}"), |header, payload| {
                matches!(header, ServerHeader::Value(..))
                    && postcard::from_bytes::<i32>(payload).unwrap() == expected
            });
        }

        fn close(mut self) {
            let _ = self.0.close(None);
            while !matches!(
                self.next(Duration::from_secs(5)),
                Event::Closed(_) | Event::Silent
            ) {}
        }
    }

    #[test]
    fn a_second_client_takes_over_the_connection() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, value, port) = server(ServerOptions::new(), None);
        let mut first = Peer::connect(port, None);
        first.wait_for_value(731);

        let mut second = Peer::connect(port, None);
        second.wait_for_value(731);
        assert!(
            matches!(
                first.next(Duration::from_secs(5)),
                Event::Closed(Some(close::REPLACED))
            ),
            "the replaced client stayed connected or was not told why"
        );

        value.set(5).unwrap();
        second.wait_for_value(5);
        assert!(server.is_connected());
        server.stop();
    }

    #[test]
    fn a_rejected_client_does_not_disturb_the_connected_one() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, value, port) = server(ServerOptions::new(), Some("secret"));
        let mut accepted = Peer::connect(port, Some("secret"));
        accepted.wait_for_value(731);

        let mut rejected = Peer::connect(port, Some("wrong"));
        assert!(
            matches!(
                rejected.next(Duration::from_secs(5)),
                Event::Closed(Some(close::TOKEN_REJECTED))
            ),
            "a rejected client must be closed without data, with the reason"
        );

        value.set(6).unwrap();
        accepted.wait_for_value(6);
        assert!(server.is_connected());
        server.stop();
    }

    #[test]
    fn repaint_requests_reach_the_client() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, _value, port) = server(ServerOptions::new(), None);
        let mut peer = Peer::connect(port, None);
        // Every synchronization ends with an immediate repaint.
        peer.wait_for(
            "initial repaint",
            |header, _| matches!(header, ServerHeader::Update(delay) if *delay == 0.0),
        );

        server.update(Some(0.5)).unwrap();
        peer.wait_for(
            "delayed repaint",
            |header, _| matches!(header, ServerHeader::Update(delay) if *delay == 0.5),
        );
        server.update(None).unwrap();
        peer.wait_for(
            "immediate repaint",
            |header, _| matches!(header, ServerHeader::Update(delay) if *delay == 0.0),
        );
        server.stop();
    }

    #[test]
    fn disconnect_client_keeps_the_server_listening() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, _value, port) = server(ServerOptions::new(), None);
        let mut first = Peer::connect(port, None);
        first.wait_for_value(731);

        server.disconnect_client(None);
        assert!(matches!(
            first.next(Duration::from_secs(5)),
            Event::Closed(Some(close::CLOSED_BY_SERVER))
        ));
        // `clients` agrees with `is_connected` from the moment it is false.
        assert!(!server.is_connected());
        assert!(server.clients().is_empty());
        wait("disconnect", || !server.is_connected());
        assert!(server.is_running());

        let mut second = Peer::connect(port, None);
        second.wait_for_value(731);
        server.stop();
    }

    #[test]
    fn rejected_handshakes_are_logged_as_warnings_only() {
        if crate::test_support::isolated() {
            return;
        }
        let port = free_port();
        let server = StateServer::new().unwrap();
        server.finalize().unwrap();
        let warning = crate::test_support::server_logs(log::Level::Warn);
        let error = crate::test_support::server_logs(log::Level::Error);
        server
            .start(port, Some(Ipv4Addr::LOCALHOST), Some("secret".into()))
            .unwrap();

        let mut rejected = Peer::connect(port, Some("wrong"));
        assert!(matches!(
            rejected.next(Duration::from_secs(5)),
            Event::Closed(Some(close::TOKEN_REJECTED))
        ));
        let message = warning.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(message.contains("wrong token"), "{message}");
        assert!(
            error.recv_timeout(Duration::from_millis(200)).is_err(),
            "a rejected handshake is not a server error"
        );
        server.stop();
    }

    #[test]
    fn connections_beyond_the_pending_limit_wait_for_a_free_slot() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, _value, port) = server(ServerOptions::new(), None);

        // Idle peers that never send a request fill every handshake slot.
        let idle: Vec<_> = (0..crate::server_core::MAX_PENDING_CONNECTIONS)
            .map(|_| TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap())
            .collect();

        let (connected, client) = mpsc::channel();
        let peer = thread::spawn(move || {
            let peer = Peer::connect(port, None);
            let _ = connected.send(());
            peer
        });
        thread::sleep(Duration::from_millis(300));
        assert!(
            client.try_recv().is_err(),
            "a connection beyond the limit was handled while every slot was busy"
        );
        assert!(!server.is_connected());

        // Closing the idle peers ends their handshakes and frees the slots.
        drop(idle);
        client.recv_timeout(Duration::from_secs(5)).unwrap();
        wait("client connected", || server.is_connected());
        drop(peer.join().unwrap());
        server.stop();
    }

    /// A disconnect resets pending signals while a worker may still be running a
    /// callback; the next connection must not start the same state's callback on
    /// a second worker before that one returns.
    #[test]
    fn callbacks_for_one_state_do_not_overlap_across_a_reconnect() {
        if crate::test_support::isolated() {
            return;
        }
        let port = free_port();
        let server = StateServer::new().unwrap();
        let signal = crate::server::Signal::<i32>::new(&server, "root.signal", true).unwrap();
        server.finalize().unwrap();
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();

        let (entered_sender, entered) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        let running = Arc::new(AtomicBool::new(false));
        let overlapped = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (flag, overlap, record) = (running.clone(), overlapped.clone(), seen.clone());
        let _handle = signal.connect(move |value: i32| {
            if flag.swap(true, Ordering::SeqCst) {
                overlap.store(true, Ordering::SeqCst);
            }
            record.lock().push(value);
            if value == 1 {
                entered_sender.send(()).unwrap();
                let _ = released.lock().recv_timeout(Duration::from_secs(5));
            }
            flag.store(false, Ordering::SeqCst);
        });

        let id = crate::hashing::generate_value_id("root.signal");
        let type_id = <i32 as Typed>::get_type().get_hash();
        let send = |peer: &mut Peer, value: i32| {
            let payload = postcard::to_stdvec(&value).unwrap();
            peer.send(
                ClientHeader::Signal(id, type_id, payload.len() as u32),
                &payload,
            );
        };
        let initial_repaint =
            |header: &ServerHeader, _: &[u8]| matches!(header, ServerHeader::Update(_));

        let mut first = Peer::connect(port, None);
        first.wait_for("first connection", initial_repaint);
        send(&mut first, 1);
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        first.close();
        wait("first disconnect", || !server.is_connected());
        thread::sleep(Duration::from_millis(50));

        let mut second = Peer::connect(port, None);
        second.wait_for("second connection", initial_repaint);
        send(&mut second, 2);
        thread::sleep(Duration::from_millis(300));
        let early = seen.lock().clone();
        let overlapped_early = overlapped.load(Ordering::SeqCst);
        let _ = release.send(());

        wait("second callback", || seen.lock().len() == 2);
        assert!(
            !overlapped_early && early == [1],
            "the second callback started while the first was still running: {early:?}"
        );
        assert!(!overlapped.load(Ordering::SeqCst));
        assert_eq!(*seen.lock(), [1, 2]);
        server.stop();
    }

    /// `Connected` means the server accepted the handshake, not merely that the
    /// handshake was sent. This peer reads the handshake and never answers.
    #[test]
    fn client_reports_connected_only_after_the_server_accepts() {
        if crate::test_support::isolated() {
            return;
        }
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(AtomicBool::new(false));
        let handshake_received = received.clone();
        let silent_server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let _handshake = socket.read();
            handshake_received.store(true, Ordering::SeqCst);
            thread::sleep(Duration::from_secs(1));
        });

        let (_state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        let mut connected = false;
        // Repeat the request until the handshake arrives, then keep watching.
        let mut deadline = Instant::now() + Duration::from_secs(5);
        let mut watching = false;
        while Instant::now() < deadline && !connected {
            if !watching {
                client.connect();
                if received.load(Ordering::SeqCst) {
                    watching = true;
                    deadline = Instant::now() + Duration::from_millis(500);
                }
            }
            connected |= client.get_state() == ConnectionState::Connected;
            thread::sleep(Duration::from_millis(1));
        }
        client.disconnect();
        silent_server.join().unwrap();
        assert!(watching, "the client never sent its handshake");
        assert!(
            !connected,
            "client reported Connected before the server accepted it"
        );
    }

    /// Until the server accepts it, a client writes nothing after its
    /// handshake, and what its UI changes meanwhile is dropped.
    #[test]
    fn a_client_sends_nothing_before_the_server_accepts_it() {
        if crate::test_support::isolated() {
            return;
        }
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (handshake_seen, seen) = mpsc::channel();
        let (accept, accepted) = mpsc::channel::<()>();
        // Each frame the client sent after its handshake, with whether the
        // server had accepted it by then.
        let (frames, received) = mpsc::channel::<(bool, Vec<u8>)>();
        let peer = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let _handshake = socket.read().unwrap();
            handshake_seen.send(()).unwrap();
            socket
                .get_ref()
                .set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            let mut is_accepted = false;
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if !is_accepted && accepted.try_recv().is_ok() {
                    // A server accepts a client with the role it grants.
                    let granted = serialize::<_, 32>(&ServerHeader::Role(Role::Active)).unwrap();
                    socket.send(Message::Binary(granted.into_bytes())).unwrap();
                    is_accepted = true;
                }
                match socket.read() {
                    Ok(Message::Binary(bytes)) => {
                        let _ = frames.send((is_accepted, bytes.to_vec()));
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(error))
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
        });

        let (state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        client.connect();
        seen.recv_timeout(Duration::from_secs(5)).unwrap();
        state.value.set_signal(5);
        assert!(
            received.recv_timeout(Duration::from_millis(300)).is_err(),
            "the client sent a message before the server accepted it"
        );
        assert_eq!(client.get_state(), ConnectionState::Connecting);

        accept.send(()).unwrap();
        wait("accepted", || {
            client.get_state() == ConnectionState::Connected
        });
        state.value.set_signal(6);
        let (after_accept, frame) = received.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(after_accept);
        // The first message is the change made after the client was accepted.
        let (header, size) = ClientHeader::deserialize(&frame).unwrap();
        assert!(matches!(header, ClientHeader::Value(..)));
        let length = header.payload_len() as usize;
        let value: i32 = postcard::from_bytes(&frame[size..size + length]).unwrap();
        assert_eq!(value, 6, "a change made while waiting was sent");
        client.disconnect();
        peer.join().unwrap();
    }

    /// `disconnect` cancels an attempt that waits for the server's answer:
    /// the connection is closed and the client reports no failure.
    #[test]
    fn disconnect_cancels_an_attempt_that_waits_for_the_server() {
        if crate::test_support::isolated() {
            return;
        }
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (handshake_seen, seen) = mpsc::channel();
        let peer = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let _handshake = socket.read().unwrap();
            handshake_seen.send(()).unwrap();
            socket
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            // The client says nothing more until it closes the connection.
            matches!(socket.read(), Ok(Message::Close(_)))
        });

        let (_state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        client.connect();
        seen.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(client.get_state(), ConnectionState::Connecting);
        client.disconnect();
        wait("cancelled", || {
            client.get_state() == ConnectionState::NotConnected
        });
        assert_eq!(client.last_reason(), None);
        assert_eq!(client.last_error(), None);
        assert!(
            peer.join().unwrap(),
            "the client did not close the connection"
        );
    }

    /// A task panic is reported even when the user disconnects as well.
    #[test]
    fn a_send_panic_is_reported_despite_a_disconnect() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, _value, port) = server(ServerOptions::new(), None);
        let (state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        client.connect();
        wait("connection", || state.value.get() == 731);

        client.inject_send_panic();
        client.disconnect();
        wait("send panic", || {
            client.get_state() == ConnectionState::Failed
        });
        let error = client.last_error().unwrap();
        assert!(error.contains("send task panicked"), "{error}");
        server.stop();
    }

    /// The callback is not asked about a request that ended while it waited
    /// behind a blocked callback.
    #[test]
    fn ended_connect_requests_are_not_asked_about() {
        if crate::test_support::isolated() {
            return;
        }
        let options = ServerOptions {
            connect_request_timeout: Duration::from_millis(300),
            ..ServerOptions::new()
        };
        let (server, _value, port) = server(options, None);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let asked = calls.clone();
        let _decide = server.on_connect_request(move |_| {
            // Only the first call outlasts the timeout.
            if asked.fetch_add(1, Ordering::SeqCst) == 0 {
                thread::sleep(Duration::from_millis(900));
            }
            true
        });
        let attempt = || {
            let (_state, client) =
                ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
            client.connect();
            client
        };

        // The first request times out in the callback; the second runs out of
        // time behind it without being asked about.
        let first = attempt();
        wait("first request", || calls.load(Ordering::SeqCst) == 1);
        let second = attempt();
        for client in [&first, &second] {
            wait("refused", || client.get_state() == ConnectionState::Failed);
            assert_eq!(client.last_reason(), Some(CloseReason::Refused));
        }
        // Once the callback returns, it is asked only about a live request.
        thread::sleep(Duration::from_millis(900));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let third = attempt();
        wait("accepted", || {
            third.get_state() == ConnectionState::Connected
        });
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        server.stop();
    }

    /// An unreachable server and a refused handshake end in `Failed` with the
    /// cause.
    #[test]
    fn failed_connection_attempts_report_the_cause() {
        if crate::test_support::isolated() {
            return;
        }
        let (_state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), free_port()).build();
        assert_eq!(client.last_error(), None);
        assert_eq!(client.last_reason(), None);
        client.connect();
        wait("unreachable server", || {
            client.get_state() == ConnectionState::Failed
        });
        assert_eq!(client.last_reason(), Some(CloseReason::Unreachable));
        let error = client.last_error().unwrap();
        assert!(error.contains("Connecting to server"), "{error}");

        let (server, _value, port) = server(ServerOptions::new(), Some("secret"));
        for (token, reason, text) in [
            (None, CloseReason::TokenRejected, "requires a token"),
            (
                Some("wrong"),
                CloseReason::TokenRejected,
                "rejected the token",
            ),
        ] {
            let builder = ClientBuilder::<ClientTestState>::new(egui::Context::default(), port);
            let builder = match token {
                Some(token) => builder.token(token.to_string()),
                None => builder,
            };
            let (_state, client) = builder.build();
            client.connect();
            wait("refused handshake", || {
                client.get_state() == ConnectionState::Failed
            });
            assert_eq!(client.last_reason(), Some(reason));
            let error = client.last_error().unwrap();
            assert!(error.contains(text), "{error}");
        }
        server.stop();

        let server = StateServer::with_options(ServerOptions {
            version: Some(3),
            ..ServerOptions::new()
        })
        .unwrap();
        server.finalize().unwrap();
        let port = free_port();
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
        let (_state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port)
                .version(4)
                .build();
        client.connect();
        wait("wrong version", || {
            client.get_state() == ConnectionState::Failed
        });
        assert_eq!(client.last_reason(), Some(CloseReason::VersionMismatch));
        server.stop();
    }

    /// An attempt the server never answers fails with `Timeout` once the
    /// connect timeout passes, after reporting `Connecting`.
    #[test]
    fn an_unanswered_attempt_times_out() {
        if crate::test_support::isolated() {
            return;
        }
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let silent_server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let _handshake = socket.read();
            thread::sleep(Duration::from_secs(2));
        });

        let (_state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port)
                .connect_timeout(Duration::from_millis(300))
                .build();
        client.connect();
        wait("connecting", || {
            client.get_state() == ConnectionState::Connecting
        });
        let start = Instant::now();
        wait("timeout", || client.get_state() == ConnectionState::Failed);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(client.last_reason(), Some(CloseReason::Timeout));
        silent_server.join().unwrap();
    }

    /// A client waits in `WaitingForApproval` while the callback decides;
    /// an accepted one connects, a refused one fails with `Refused`, and the
    /// connected client is not disturbed.
    #[test]
    fn connect_requests_decide_while_the_client_waits() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, _value, port) = server(ServerOptions::new(), None);
        let (seen, requests) = mpsc::channel();
        let (answer, answers) = mpsc::channel::<bool>();
        let answers = Mutex::new(answers);
        let _decide = server.on_connect_request(move |request| {
            assert!(request.is_pending());
            seen.send(request.address().to_string()).unwrap();
            answers
                .lock()
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or(false)
        });
        let client = || {
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port)
                .build()
                .1
        };

        let first = client();
        first.connect();
        wait("waiting for approval", || {
            first.get_state() == ConnectionState::WaitingForApproval
        });
        let address = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(address.starts_with("127.0.0.1:"), "{address}");
        answer.send(true).unwrap();
        wait("accepted", || {
            first.get_state() == ConnectionState::Connected
        });

        let second = client();
        second.connect();
        requests.recv_timeout(Duration::from_secs(5)).unwrap();
        answer.send(false).unwrap();
        wait("refused", || second.get_state() == ConnectionState::Failed);
        assert_eq!(second.last_reason(), Some(CloseReason::Refused));
        assert_eq!(first.get_state(), ConnectionState::Connected);
        server.stop();
    }

    /// `clients` lists the connected client exactly while it is connected,
    /// and a kept `ClientInfo` disconnects only its own connection, also
    /// after a stop and a start of the server.
    #[test]
    fn clients_follow_the_connection_and_a_stale_info_disconnects_nothing() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, _value, port) = server(ServerOptions::new(), None);
        let (sender, events) = mpsc::channel::<(&str, ClientInfo)>();
        let connect = sender.clone();
        let _on_connect = server.on_connect(move |client| {
            connect.send(("connect", client)).unwrap();
        });
        let _on_disconnect = server.on_disconnect(move |client| {
            sender.send(("disconnect", client)).unwrap();
        });
        let next = || events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(server.clients().is_empty());

        let (_state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port)
                .description("operator")
                .build();
        client.connect();
        wait("connected", || {
            client.get_state() == ConnectionState::Connected
        });
        let (event, first) = next();
        assert_eq!(event, "connect");
        assert_eq!(first.role(), Role::Active);
        assert_eq!(first.description(), "operator");
        assert_eq!(server.clients(), std::slice::from_ref(&first));

        server.stop();
        assert_eq!(next(), ("disconnect", first.clone()));
        assert!(server.clients().is_empty());
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
        wait("disconnected", || {
            client.get_state() != ConnectionState::Connected
        });
        client.connect();
        wait("connected again", || {
            client.get_state() == ConnectionState::Connected
        });
        let (event, second) = next();
        assert_eq!(event, "connect");
        assert_ne!(second, first, "a new connection kept the old info");
        assert_eq!(second.address().split(':').next(), Some("127.0.0.1"));

        server.disconnect_client(Some(&first));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(client.get_state(), ConnectionState::Connected);
        assert_eq!(server.clients(), std::slice::from_ref(&second));

        server.disconnect_client(Some(&second));
        wait("disconnected by the server", || {
            client.get_state() == ConnectionState::Disconnected
        });
        assert_eq!(client.last_reason(), Some(CloseReason::ClosedByServer));
        assert!(server.clients().is_empty());
        assert_eq!(next(), ("disconnect", second));
        server.stop();
    }

    /// `connect_as` while the client waits for approval or is connected
    /// changes neither the role asked for nor the granted one, so the
    /// automatic reconnect after the server went away asks for the active
    /// role again and gets it.
    #[test]
    fn connect_as_during_a_connection_keeps_the_role_across_a_reconnect() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, _value, port) = server(ServerOptions::new(), None);
        let (answer, answers) = mpsc::channel::<bool>();
        let answers = Mutex::new(answers);
        let decide = server.on_connect_request(move |_| {
            answers
                .lock()
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or(false)
        });
        let (_state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port)
                .reconnect(Reconnect {
                    delay: Duration::from_millis(50),
                    max_delay: Duration::from_millis(100),
                    busy_delay: Duration::from_millis(100),
                })
                .build();
        client.connect();
        wait("waiting for approval", || {
            client.get_state() == ConnectionState::WaitingForApproval
        });
        client.connect_as(Role::Passive);
        assert_eq!(client.role(), Role::Active);
        answer.send(true).unwrap();
        wait("accepted", || {
            client.get_state() == ConnectionState::Connected
        });
        assert_eq!(client.role(), Role::Active);
        client.connect_as(Role::Passive);
        assert_eq!(client.role(), Role::Active);

        drop(decide);
        server.stop();
        wait("lost", || client.get_state() != ConnectionState::Connected);
        assert_eq!(client.role(), Role::Active, "the grant was forgotten");
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
        wait("reconnected", || {
            client.get_state() == ConnectionState::Connected
        });
        assert_eq!(client.role(), Role::Active);
        server.stop();
    }

    /// A panicking connect-request callback refuses the client at once and
    /// reports the panic.
    #[test]
    fn a_panicking_connect_request_callback_refuses_the_client() {
        if crate::test_support::isolated() {
            return;
        }
        let error = crate::test_support::server_logs(log::Level::Error);
        let (server, _value, port) = server(ServerOptions::new(), None);
        let _decide = server.on_connect_request(|_| panic!("deciding failed"));
        let (_state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        let started = Instant::now();
        client.connect();
        wait("refused", || client.get_state() == ConnectionState::Failed);
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "the refusal waited for the timeout"
        );
        assert_eq!(client.last_reason(), Some(CloseReason::Refused));
        // The client is refused before the worker reports the panic, so other
        // errors may come first.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut logged = Vec::new();
        while !logged
            .iter()
            .any(|message: &String| message.contains("panicked"))
        {
            let left = deadline.saturating_duration_since(Instant::now());
            match error.recv_timeout(left) {
                Ok(message) => logged.push(message),
                Err(_) => panic!("no panic was logged: {logged:?}"),
            }
        }
        server.stop();
    }

    /// An established connection that ends reports why: the server's reason,
    /// or none when the client closed it itself.
    #[test]
    fn ended_connections_report_the_reason() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, _value, port) = server(ServerOptions::new(), None);
        let connect = || {
            let (_state, client) =
                ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
            client.connect();
            wait("connected", || {
                client.get_state() == ConnectionState::Connected
            });
            client
        };

        let first = connect();
        let second = connect();
        wait("replaced", || {
            first.get_state() == ConnectionState::Disconnected
        });
        assert_eq!(first.last_reason(), Some(CloseReason::Replaced));
        assert!(first.last_error().is_some());

        server.disconnect_client(None);
        wait("disconnected by the server", || {
            second.get_state() == ConnectionState::Disconnected
        });
        assert_eq!(second.last_reason(), Some(CloseReason::ClosedByServer));

        let third = connect();
        third.disconnect();
        wait("disconnected by the client", || {
            third.get_state() == ConnectionState::Disconnected
        });
        assert_eq!(third.last_reason(), None);
        assert_eq!(third.last_error(), None);

        let fourth = connect();
        server.stop();
        wait("server stopped", || {
            fourth.get_state() == ConnectionState::Disconnected
        });
        assert_eq!(fourth.last_reason(), Some(CloseReason::ServerStopped));
    }

    /// Waits short enough for the tests to see several attempts.
    /// The shortest waits the client makes.
    const QUICK_RECONNECT: crate::Reconnect = crate::Reconnect {
        delay: Duration::from_millis(100),
        max_delay: Duration::from_millis(100),
        busy_delay: Duration::from_millis(100),
    };

    /// A client that reconnects by itself, not connected yet.
    fn reconnecting_client(port: u16) -> crate::Client {
        ClientBuilder::<ClientTestState>::new(egui::Context::default(), port)
            .reconnect(QUICK_RECONNECT)
            .build()
            .1
    }

    /// Tells that `client` stays in `state` while it would have made several
    /// attempts.
    fn stays(client: &crate::Client, state: ConnectionState) -> bool {
        thread::sleep(Duration::from_millis(350));
        client.get_state() == state
    }

    /// A reconnecting client keeps trying until the server is up, and again
    /// after the server stopped, until it disconnects; a server that
    /// disconnects it is not reconnected to.
    #[test]
    fn a_reconnecting_client_waits_for_the_server() {
        if crate::test_support::isolated() {
            return;
        }
        let port = free_port();
        let client = reconnecting_client(port);
        client.connect();
        wait("server unreachable", || {
            client.get_state() == ConnectionState::Reconnecting
        });
        assert_eq!(client.last_reason(), Some(CloseReason::Unreachable));
        assert!(client.last_error().is_some());

        let (server, _value, _) = server_on(ServerOptions::new(), None, port);
        wait("connected once the server is up", || {
            client.get_state() == ConnectionState::Connected
        });

        server.disconnect_client(None);
        wait("disconnected by the server", || {
            client.get_state() == ConnectionState::Disconnected
        });
        assert_eq!(client.last_reason(), Some(CloseReason::ClosedByServer));
        assert!(stays(&client, ConnectionState::Disconnected));
        assert!(!server.is_connected());

        client.connect();
        wait("connected again", || {
            client.get_state() == ConnectionState::Connected
        });
        server.stop();
        wait("server stopped", || {
            client.get_state() == ConnectionState::Reconnecting
        });
        assert!(matches!(
            client.last_reason(),
            Some(CloseReason::ServerStopped | CloseReason::Unreachable)
        ));

        client.disconnect();
        wait("reconnecting stopped", || {
            client.get_state() == ConnectionState::NotConnected
        });
        assert_eq!(client.last_reason(), None);
        assert!(stays(&client, ConnectionState::NotConnected));
    }

    /// A client the server refuses as busy tries again and gets in once the
    /// connected client leaves; a replaced client does not take the
    /// connection back.
    #[test]
    fn a_reconnecting_client_retries_only_causes_that_can_pass() {
        if crate::test_support::isolated() {
            return;
        }
        let options = ServerOptions {
            client_policy: crate::server::ClientPolicy::Reject,
            ..ServerOptions::new()
        };
        let (rejecting, _value, port) = server(options, None);
        let first = reconnecting_client(port);
        first.connect();
        wait("first connected", || {
            first.get_state() == ConnectionState::Connected
        });
        let second = reconnecting_client(port);
        second.connect();
        wait("second refused as busy", || {
            second.get_state() == ConnectionState::Reconnecting
        });
        assert_eq!(second.last_reason(), Some(CloseReason::Busy));
        assert_eq!(first.get_state(), ConnectionState::Connected);

        first.disconnect();
        wait("second connected once the first left", || {
            second.get_state() == ConnectionState::Connected
        });
        rejecting.stop();

        let (server, _value, port) = server(ServerOptions::new(), None);
        let first = reconnecting_client(port);
        first.connect();
        wait("first connected", || {
            first.get_state() == ConnectionState::Connected
        });
        let second = reconnecting_client(port);
        second.connect();
        wait("first replaced", || {
            first.get_state() == ConnectionState::Disconnected
        });
        assert_eq!(first.last_reason(), Some(CloseReason::Replaced));
        assert!(stays(&first, ConnectionState::Disconnected));
        assert_eq!(second.get_state(), ConnectionState::Connected);
        server.stop();
    }

    /// A disconnect cancels an attempt that is opening the connection, also
    /// with reconnecting, and one made before the next connect does not
    /// cancel it.
    #[test]
    fn disconnect_cancels_an_opening_attempt() {
        if crate::test_support::isolated() {
            return;
        }
        // A listener that never answers keeps the attempt opening.
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = reconnecting_client(port);
        client.disconnect();
        client.connect();
        wait("connecting", || {
            client.get_state() == ConnectionState::Connecting
        });
        assert!(stays(&client, ConnectionState::Connecting));
        client.disconnect();
        wait("cancelled", || {
            client.get_state() == ConnectionState::NotConnected
        });
        assert!(stays(&client, ConnectionState::NotConnected));
        drop(listener);
    }

    /// `disconnect` followed by `connect` reconnects: the connection the user
    /// closed ends without a reason, and the `connect` made after it is kept.
    #[test]
    fn disconnect_then_connect_reconnects() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, _value, port) = server(ServerOptions::new(), None);
        let connects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = connects.clone();
        let _on_connect = server.on_connect(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        });

        // Without a reconnect policy only the `connect` brings the client back.
        let (_state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        client.connect();
        wait("connected", || {
            client.get_state() == ConnectionState::Connected
        });

        for connection in 2..=3 {
            client.disconnect();
            client.connect();
            wait("the next connection", || {
                connects.load(Ordering::SeqCst) == connection
                    && client.get_state() == ConnectionState::Connected
            });
            assert_eq!(client.last_reason(), None);
            assert_eq!(client.last_error(), None);
        }

        // A `connect` while connected asks for nothing, also after the
        // disconnect that follows it.
        client.connect();
        client.disconnect();
        wait("disconnected", || {
            client.get_state() == ConnectionState::Disconnected
        });
        assert!(stays(&client, ConnectionState::Disconnected));
        assert_eq!(client.last_reason(), None);
        assert_eq!(connects.load(Ordering::SeqCst), 3);
        server.stop();
    }

    const FORWARD: u8 = 0;
    const HOLD: u8 = 1;
    const CLOSE: u8 = 2;

    /// Forwards one connection to `target` while `link` is [`FORWARD`]. With
    /// [`HOLD`] it keeps both sockets open and moves nothing, like a network
    /// that silently dropped the connection; [`CLOSE`] ends it.
    fn link_to(target: u16) -> (u16, Arc<std::sync::atomic::AtomicU8>) {
        use std::io::{ErrorKind, Read, Write};
        use std::sync::atomic::AtomicU8;

        fn forward(mut from: TcpStream, mut to: TcpStream, link: Arc<AtomicU8>) {
            from.set_read_timeout(Some(Duration::from_millis(10)))
                .unwrap();
            let mut buffer = [0; 4096];
            loop {
                match link.load(Ordering::Acquire) {
                    FORWARD => {}
                    HOLD => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    _ => return,
                }
                match from.read(&mut buffer) {
                    Ok(0) => return,
                    Ok(read) => {
                        if to.write_all(&buffer[..read]).is_err() {
                            return;
                        }
                    }
                    Err(error)
                        if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                    Err(_) => return,
                }
            }
        }

        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let link = Arc::new(AtomicU8::new(FORWARD));
        let state = link.clone();
        thread::spawn(move || {
            let (client, _) = listener.accept().unwrap();
            let server = TcpStream::connect((Ipv4Addr::LOCALHOST, target)).unwrap();
            let (from_server, to_client) =
                (server.try_clone().unwrap(), client.try_clone().unwrap());
            let back = state.clone();
            thread::spawn(move || forward(from_server, to_client, back));
            forward(client, server, state);
        });
        (port, link)
    }

    /// `disconnect` does not wait for the server: on a connection the network
    /// dropped silently the client is disconnected at once, not when a
    /// heartbeat or the operating system gives the connection up.
    #[test]
    fn disconnect_does_not_wait_for_a_silent_server() {
        if crate::test_support::isolated() {
            return;
        }
        // Without a heartbeat nothing but the disconnect ends the connection.
        let mut options = ServerOptions::new();
        options.heartbeat_timeout = None;
        let (server, _value, server_port) = server(options, None);
        let (port, link) = link_to(server_port);
        let (_state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        client.connect();
        wait("connected", || {
            client.get_state() == ConnectionState::Connected
        });

        link.store(HOLD, Ordering::Release);
        let start = Instant::now();
        client.disconnect();
        wait("disconnected", || {
            client.get_state() == ConnectionState::Disconnected
        });
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(client.last_reason(), None);

        link.store(CLOSE, Ordering::Release);
        server.stop();
    }

    const PANIC_VALUE: i32 = -13;

    /// An `i32` whose client-side decoding panics on [`PANIC_VALUE`], standing
    /// in for a panicking user `Deserialize` implementation.
    #[derive(Clone, Serialize)]
    struct PanicOnDecode(i32);

    impl<'de> Deserialize<'de> for PanicOnDecode {
        fn deserialize<D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> std::result::Result<Self, D::Error> {
            let value = i32::deserialize(deserializer)?;
            if value == PANIC_VALUE {
                panic!("injected receive task panic");
            }
            Ok(Self(value))
        }
    }

    // SAFETY: serialized exactly like the wrapped `i32`.
    unsafe impl Typed for PanicOnDecode {
        fn get_type() -> crate::ObjectType {
            <i32 as Typed>::get_type()
        }
    }

    // SAFETY: same shape and meaning as the wrapped `i32`.
    unsafe impl crate::InitialValue for PanicOnDecode {
        fn init_value(&self) -> crate::InitValue {
            crate::InitialValue::init_value(&self.0)
        }
    }

    /// Like [`ClientTestState`], with a value that can panic the receive task.
    struct PanicTestState {
        value: crate::Value<PanicOnDecode>,
    }

    impl crate::State for PanicTestState {
        const NAME: &'static str = "PanicTestState";

        fn new(c: &mut impl crate::StatesCreator) -> Self {
            Self {
                value: c.value("value", PanicOnDecode(0)),
            }
        }
    }

    /// A panic while applying a server message ends the connection in `Failed`
    /// instead of stopping the client, and the next connection works in both
    /// directions.
    #[test]
    fn a_receive_task_panic_fails_the_connection_and_the_client_recovers() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, value, port) = server(ServerOptions::new(), None);
        let (state, client) =
            ClientBuilder::<PanicTestState>::new(egui::Context::default(), port).build();
        client.connect();
        wait("first connection", || state.value.get().0 == 731);

        value.set(PANIC_VALUE).unwrap();
        wait("receive panic", || {
            client.get_state() == ConnectionState::Failed
        });
        let error = client.last_error().unwrap();
        assert!(
            error.contains("receive task panicked: injected receive task panic"),
            "{error}"
        );
        wait("server disconnect", || !server.is_connected());

        value.set(5).unwrap();
        wait("reconnection", || {
            client.connect();
            state.value.get().0 == 5
        });
        assert_eq!(client.get_state(), ConnectionState::Connected);
        state.value.set_signal(PanicOnDecode(9));
        wait("client write", || value.get().unwrap() == 9);
        client.disconnect();
        server.stop();
    }

    /// A panic in the send task ends the connection in `Failed`, closes the
    /// socket, and keeps the outgoing queue for the next connection.
    #[test]
    fn a_send_task_panic_fails_the_connection_and_the_client_recovers() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, value, port) = server(ServerOptions::new(), None);
        let (state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        client.connect();
        wait("first connection", || state.value.get() == 731);

        client.inject_send_panic();
        wait("send panic", || {
            client.get_state() == ConnectionState::Failed
        });
        let error = client.last_error().unwrap();
        assert!(
            error.contains("send task panicked: injected send task panic"),
            "{error}"
        );
        wait("server disconnect", || !server.is_connected());

        value.set(5).unwrap();
        wait("reconnection", || {
            client.connect();
            state.value.get() == 5
        });
        assert_eq!(client.get_state(), ConnectionState::Connected);
        state.value.set_signal(9);
        wait("client write", || value.get().unwrap() == 9);
        client.disconnect();
        server.stop();
    }

    /// Repaint delays come from server code unchecked; one that does not fit
    /// in a `Duration` must not panic the client.
    #[test]
    fn an_unrepresentable_repaint_delay_keeps_the_client_connected() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, value, port) = server(ServerOptions::new(), None);
        let (state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        client.connect();
        wait("first connection", || state.value.get() == 731);

        server.update(Some(f32::INFINITY)).unwrap();
        server.update(Some(1e20)).unwrap();
        value.set(5).unwrap();
        wait("update after the delays", || state.value.get() == 5);
        assert_eq!(client.get_state(), ConnectionState::Connected);
        client.disconnect();
        server.stop();
    }

    /// A connection request made before the background task starts waiting
    /// must not be lost.
    #[test]
    fn connect_requested_right_after_build_is_not_lost() {
        if crate::test_support::isolated() {
            return;
        }
        let (server, _value, port) = server(ServerOptions::new(), None);
        let (state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        client.connect();
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.value.get() != 731 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            state.value.get(),
            731,
            "the single connect request was lost"
        );
        client.disconnect();
        server.stop();
    }

    /// Pins current behavior: writes made while disconnected are discarded, and
    /// the reconnect synchronization restores the server's value.
    #[test]
    fn writes_made_while_disconnected_are_replaced_by_the_server_value() {
        if crate::test_support::isolated() {
            return;
        }
        let port = free_port();
        let server = StateServer::new().unwrap();
        let value = crate::server::Value::new(&server, "root.value", 7_i32, false).unwrap();
        server.finalize().unwrap();
        let (sender, received) = mpsc::channel();
        let _handle = value.connect(move |new| {
            let _ = sender.send(new);
        });
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();

        let (state, client) =
            ClientBuilder::<ClientTestState>::new(egui::Context::default(), port).build();
        wait("first connection", || {
            client.connect();
            server.is_connected() && state.value.get() == 7
        });
        server.stop();
        wait("client disconnect", || {
            client.get_state() != ConnectionState::Connected
        });

        state.value.set_signal(99);
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
        wait("reconnection", || {
            client.connect();
            server.is_connected() && state.value.get() == 7
        });
        thread::sleep(Duration::from_millis(200));
        assert!(
            received.try_recv().is_err(),
            "an offline write reached the server"
        );
        assert_eq!(value.get().unwrap(), 7);
        client.disconnect();
        server.stop();
    }

    /// Items are limited to `VALUE_MAX_SIZE` each, but a full replacement is one
    /// message; a large collection must still reach the client.
    #[test]
    fn a_collection_larger_than_one_frame_reaches_the_client() {
        if crate::test_support::isolated() {
            return;
        }
        let port = free_port();
        let server = StateServer::new().unwrap();
        let items = crate::server::VecState::<String>::new(&server, "root.items").unwrap();
        server.finalize().unwrap();
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();

        let (state, client) =
            ClientBuilder::<CollectionTestState>::new(egui::Context::default(), port).build();
        wait("connection", || {
            client.connect();
            server.is_connected()
        });
        items.set(vec!["x".repeat(VALUE_MAX_SIZE - 8); 13]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while state.items.read(Vec::len) != 13 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            state.items.read(Vec::len),
            13,
            "client state: {:?}",
            client.get_state() == ConnectionState::Connected
        );
        client.disconnect();
        server.stop();
    }

    struct DataTestState {
        _data: crate::Data<u16>,
        _multi: crate::DataMulti<u16>,
    }

    impl crate::State for DataTestState {
        const NAME: &'static str = "DataTestState";

        fn new(c: &mut impl crate::StatesCreator) -> Self {
            Self {
                _data: c.data("data"),
                _multi: c.data_multi("multi"),
            }
        }
    }

    /// Two producers write the same Data and DataMulti while a client connects
    /// again and again. A producer in the connect window used to block the
    /// synchronization, and with it the run loop, so the server could no longer
    /// be stopped (D1).
    #[test]
    fn data_writers_during_reconnects_do_not_block_the_server() {
        use std::sync::atomic::{AtomicBool, Ordering};

        if crate::test_support::isolated() {
            return;
        }
        let port = free_port();
        let server = StateServer::new().unwrap();
        let data = crate::server::Data::<u16>::new(&server, "root.data", false).unwrap();
        let multi = crate::server::DataMulti::<u16>::new(&server, "root.multi", false).unwrap();
        server.finalize().unwrap();
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let writers: Vec<_> = (0..2_u16)
            .map(|writer| {
                let (data, multi, stop) = (data.clone(), multi.clone(), stop.clone());
                thread::spawn(move || {
                    let mut round = 0_u16;
                    while !stop.load(Ordering::Acquire) {
                        round = round.wrapping_add(1);
                        data.set(&[writer, round], false).unwrap();
                        data.add(&[round], false).unwrap();
                        multi.set(u32::from(writer), &[round], false).unwrap();
                        multi.add(u32::from(writer), &[round], false).unwrap();
                    }
                })
            })
            .collect();

        for _ in 0..5 {
            let (_state, client) =
                ClientBuilder::<DataTestState>::new(egui::Context::default(), port).build();
            wait("connection", || {
                client.connect();
                server.is_connected()
            });
            thread::sleep(Duration::from_millis(50));
            client.disconnect();
            wait("disconnect", || !server.is_connected());
        }

        stop.store(true, Ordering::Release);
        for writer in writers {
            writer.join().unwrap();
        }
        server.stop();
    }

    /// Like [`a_collection_larger_than_one_frame_reaches_the_client`], for a map
    /// that is already set when the client connects, so the initial sync is split.
    #[test]
    fn a_map_larger_than_one_frame_is_synced_to_the_client() {
        if crate::test_support::isolated() {
            return;
        }
        let port = free_port();
        let server = StateServer::new().unwrap();
        let entries = crate::server::MapState::<u32, String>::new(&server, "root.entries").unwrap();
        server.finalize().unwrap();
        entries
            .set(
                (0..13)
                    .map(|key| (key, "x".repeat(VALUE_MAX_SIZE - 16)))
                    .collect(),
            )
            .unwrap();
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();

        let (state, client) =
            ClientBuilder::<CollectionTestState>::new(egui::Context::default(), port).build();
        wait("connection", || {
            client.connect();
            server.is_connected()
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while state.entries.read(|map| map.len()) != 13 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(state.entries.read(|map| map.len()), 13);
        assert!(
            state
                .entries
                .read(|map| map.values().all(|v| v.len() == VALUE_MAX_SIZE - 16))
        );
        client.disconnect();
        server.stop();
    }

    /// A temporary web page directory, removed on drop.
    struct WebDir(std::path::PathBuf);

    impl WebDir {
        fn new(index: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "egui-states-page-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("index.html"), index).unwrap();
            std::fs::write(path.join("app.wasm"), b"\0asm").unwrap();
            Self(path)
        }
    }

    impl Drop for WebDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn web_options(page: &WebDir) -> ServerOptions {
        let mut options = ServerOptions::new();
        options.web_path = Some(page.0.clone());
        options
    }

    /// Sends raw request bytes, possibly in pieces, and reads until the server closes.
    fn http(port: u16, parts: &[&[u8]]) -> String {
        use std::io::{Read, Write};
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                thread::sleep(Duration::from_millis(50));
            }
            stream.write_all(part).unwrap();
        }
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response);
        String::from_utf8_lossy(&response).into_owned()
    }

    fn get(port: u16, path: &str) -> String {
        http(
            port,
            &[format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes()],
        )
    }

    /// Opens a WebSocket the way a browser page from `origin` would, and
    /// returns the status the server answered the upgrade with.
    fn upgrade_from(port: u16, origin: &str) -> u16 {
        use tungstenite::client::IntoClientRequest;
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let mut request = format!("ws://127.0.0.1:{port}/ws")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("Origin", origin.parse().unwrap());
        match tungstenite::client(request, stream) {
            Ok((_socket, response)) => response.status().as_u16(),
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response))) => {
                response.status().as_u16()
            }
            Err(error) => panic!("unexpected handshake failure: {error:?}"),
        }
    }

    #[test]
    fn browser_pages_from_other_origins_cannot_connect() {
        if crate::test_support::isolated() {
            return;
        }
        let mut options = ServerOptions::new();
        options.allowed_origins = vec!["http://localhost:8090".into()];
        let (server, value, port) = server(options, None);
        let mut peer = Peer::connect(port, None);
        peer.wait_for_value(731);

        assert_eq!(upgrade_from(port, "https://news.example"), 403);
        assert_eq!(upgrade_from(port, "null"), 403);
        // A page the server served itself, and an allowed origin.
        assert_eq!(upgrade_from(port, &format!("http://127.0.0.1:{port}")), 101);
        assert_eq!(upgrade_from(port, "http://localhost:8090"), 101);

        // The refused pages did not replace the connected client.
        value.set(5).unwrap();
        peer.wait_for_value(5);
        assert!(server.is_connected());
        server.stop();
    }

    #[test]
    fn malformed_allowed_origins_are_rejected() {
        let mut options = ServerOptions::new();
        options.allowed_origins = vec!["localhost:8090".into()];
        let error = StateServer::with_options(options).err().unwrap();
        assert!(error.message().contains("allowed origin"), "{error}");
    }

    #[test]
    fn web_path_is_resolved_at_creation_and_read_by_start_web() {
        let server = StateServer::new().unwrap();
        assert_eq!(server.web_path(), None);
        let error = server.start_web().unwrap_err();
        assert!(error.message().contains("web_path"), "{error}");
        assert!(!server.is_web_running());

        // A relative path is made absolute; the directory need not exist yet.
        let mut options = ServerOptions::new();
        options.web_path = Some("not-built-yet".into());
        let server = StateServer::with_options(options).unwrap();
        let expected = std::env::current_dir().unwrap().join("not-built-yet");
        assert_eq!(server.web_path(), Some(expected));
        let error = server.start_web().unwrap_err();
        assert!(
            error.message().starts_with("reading ") && error.message().contains("not-built-yet"),
            "{error}"
        );
        assert!(!server.is_web_running());

        let mut options = ServerOptions::new();
        options.web_path = Some(PathBuf::new());
        assert!(StateServer::with_options(options).is_err());
    }

    #[test]
    fn web_page_and_client_share_the_port_and_switch_at_runtime() {
        if crate::test_support::isolated() {
            return;
        }
        let dir = WebDir::new("first");
        let index = dir.0.join("index.html");
        let (server, value, port) = server(web_options(&dir), None);
        assert_eq!(server.web_path().as_deref(), Some(dir.0.as_path()));
        assert!(!server.is_web_running());

        let mut peer = Peer::connect(port, None);
        peer.wait_for_value(731);

        // Configured but not started: HTTP requests fail the WebSocket handshake.
        assert!(!get(port, "/").starts_with("HTTP/1.1 200"));

        // Started while running and while a client is connected.
        server.start_web().unwrap();
        assert!(server.is_web_running());
        let page = get(port, "/");
        assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
        assert!(page.ends_with("\r\n\r\nfirst"), "{page}");
        let wasm = get(port, "/app.wasm");
        assert!(
            wasm.contains("Content-Type: application/wasm\r\n"),
            "{wasm}"
        );
        assert!(get(port, "/missing.js").starts_with("HTTP/1.1 404"));
        let head = http(port, &[b"HEAD / HTTP/1.1\r\n\r\n"]);
        assert!(
            head.starts_with("HTTP/1.1 200") && head.ends_with("\r\n\r\n"),
            "{head}"
        );
        let post = http(port, &[b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\nhi"]);
        assert!(post.starts_with("HTTP/1.1 405"), "{post}");
        let garbage = http(port, &[b"\x00\x01 not http\r\n\r\n"]);
        assert!(garbage.starts_with("HTTP/1.1 400"), "{garbage}");

        // Changes on disk are served once start_web reloads the page.
        std::fs::write(&index, "second").unwrap();
        assert!(get(port, "/").ends_with("first"));
        server.start_web().unwrap();
        assert!(get(port, "/").ends_with("second"));

        // A failed reload keeps the current page.
        std::fs::remove_file(&index).unwrap();
        assert!(server.start_web().is_err());
        assert!(server.is_web_running());
        assert!(get(port, "/").ends_with("second"));

        // Stopped, HTTP requests fail the WebSocket handshake as before; the
        // path stays configured.
        std::fs::write(&index, "third").unwrap();
        server.stop_web();
        assert!(!server.is_web_running());
        assert_eq!(server.web_path().as_deref(), Some(dir.0.as_path()));
        assert!(!get(port, "/").starts_with("HTTP/1.1 200"));

        // Serving can be started again.
        server.start_web().unwrap();
        assert!(get(port, "/").ends_with("third"));

        // None of the above disturbed the connected client.
        value.set(5).unwrap();
        peer.wait_for_value(5);
        assert!(server.is_connected());
        server.stop();
    }

    #[test]
    fn web_reload_only_blocks_changes_to_the_same_mount() {
        if crate::test_support::isolated() {
            return;
        }
        let root = WebDir::new("gui");
        let docs = WebDir::new("old");
        let (server, value, port) = server(web_options(&root), None);
        let mut peer = Peer::connect(port, None);
        peer.wait_for_value(731);
        server.start_web_at("/docs", Some(&docs.0)).unwrap();
        std::fs::write(docs.0.join("index.html"), "new").unwrap();

        let web = server.inner.server.read().web();
        let (entered, loading) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        *web.before_load.lock() = Some(Box::new(move || {
            entered.send(()).unwrap();
            paused.recv_timeout(Duration::from_secs(10)).unwrap();
        }));
        thread::scope(|scope| {
            let reload = scope.spawn(|| server.start_web_at("/docs/", None));
            loading.recv_timeout(Duration::from_secs(5)).unwrap();
            let stop = scope.spawn(|| server.stop_web_at("/docs"));
            wait("stop waiting for reload", || {
                web.pending_changes("/docs") == 2
            });

            assert!(
                server
                    .inner
                    .server
                    .try_write_for(Duration::from_secs(1))
                    .is_some()
            );
            assert!(server.is_web_running_at("/docs").unwrap());
            assert!(get(port, "/docs/").ends_with("old"));
            server.start_web().unwrap();
            assert!(get(port, "/").ends_with("gui"));
            value.set(42).unwrap();
            peer.wait_for_value(42);

            resume.send(()).unwrap();
            reload.join().unwrap().unwrap();
            stop.join().unwrap().unwrap();
        });
        assert_eq!(web.pending_changes("/docs"), 0);
        assert!(!server.is_web_running_at("/docs/").unwrap());
        assert!(server.is_web_running());
        server.stop();
    }

    #[test]
    fn web_mount_changes_during_a_response_preserve_the_client_and_other_sites() {
        use std::io::{BufRead, BufReader, Read, Write};
        if crate::test_support::isolated() {
            return;
        }
        let root = WebDir::new("gui");
        let docs = WebDir::new("docs");
        let payload = vec![b'x'; 8 * 1024 * 1024];
        std::fs::write(docs.0.join("asset"), &payload).unwrap();
        let (server, value, port) = server(web_options(&root), Some("secret"));
        let mut peer = Peer::connect(port, Some("secret"));
        peer.wait_for_value(731);

        server.start_web_at("/docs/", Some(&docs.0)).unwrap();
        assert!(!server.is_web_running());
        let missing = get(port, "/");
        assert!(missing.starts_with("HTTP/1.1 404"));
        assert!(missing.contains("\r\nCache-Control: no-store\r\n"));
        let redirect = get(port, "/docs?v=1");
        assert!(redirect.starts_with("HTTP/1.1 307"));
        assert!(redirect.contains("\r\nLocation: /docs/?v=1\r\n"));
        assert!(redirect.contains("\r\nCache-Control: no-store\r\n"));
        let response = get(port, "/docs/");
        assert!(response.ends_with("docs"));
        assert!(response.contains("\r\nCache-Control: no-cache\r\n"));
        let etag = response
            .lines()
            .find(|line| line.starts_with("ETag: "))
            .unwrap();
        let conditional = format!(
            "GET /docs/ HTTP/1.1\r\nIf-None-Match: {}\r\n\r\n",
            &etag[6..]
        );
        assert!(http(port, &[conditional.as_bytes()]).starts_with("HTTP/1.1 304"));

        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(b"GET /docs/asset HTTP/1.1\r\n\r\n")
            .unwrap();
        let mut reader = BufReader::new(stream);
        for line in reader.by_ref().lines() {
            if line.unwrap().is_empty() {
                break;
            }
        }
        // Leave the large body unread while other requests and updates complete.
        server.start_web().unwrap();
        std::fs::write(docs.0.join("asset"), "updated").unwrap();
        server.start_web_at("/docs", None).unwrap();
        assert!(get(port, "/docs/asset").ends_with("updated"));
        server.stop_web_at("/docs/").unwrap();
        assert!(get(port, "/docs/").starts_with("HTTP/1.1 404"));
        assert!(get(port, "/").ends_with("gui"));
        value.set(17).unwrap();
        peer.wait_for_value(17);
        let mut body = Vec::new();
        reader.read_to_end(&mut body).unwrap();
        assert_eq!(body.len(), payload.len());
        assert!(body == payload);
        server.start_web_at("/docs", None).unwrap();
        server.stop_web();
        assert!(get(port, "/docs/").ends_with("docs"));
        assert!(server.is_connected());
        server.stop();
    }

    #[test]
    fn idle_connections_do_not_block_new_clients() {
        if crate::test_support::isolated() {
            return;
        }
        let page = WebDir::new("page");
        for serve_page in [false, true] {
            let (server, _value, port) = server(web_options(&page), None);
            if serve_page {
                server.start_web().unwrap();
            }
            // Like a browser's speculative connection that never sends a request.
            let _idle = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            thread::sleep(Duration::from_millis(50));

            // Peer waits 5s, well below the 10s handshake timeout.
            let mut peer = Peer::connect(port, None);
            peer.wait_for_value(731);
            if serve_page {
                assert!(get(port, "/").ends_with("page"));
            }
            server.stop();
        }
    }

    #[test]
    fn a_request_head_split_across_packets_is_served() {
        if crate::test_support::isolated() {
            return;
        }
        let page = WebDir::new("page");
        let (server, _value, port) = server(web_options(&page), None);
        server.start_web().unwrap();

        let response = http(port, &[b"GET / HTTP/1.1\r\nHo", b"st: localhost\r\n\r\n"]);
        assert!(
            response.starts_with("HTTP/1.1 200") && response.ends_with("page"),
            "{response}"
        );
        server.stop();
    }

    #[test]
    fn web_page_set_before_start_survives_restart() {
        if crate::test_support::isolated() {
            return;
        }
        let page = WebDir::new("page");
        let server = StateServer::with_options(web_options(&page)).unwrap();
        server.finalize().unwrap();
        server.start_web().unwrap();

        for _ in 0..2 {
            let port = free_port();
            server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
            assert!(get(port, "/").ends_with("page"));
            server.stop();
            assert!(server.is_web_running());
        }
        assert_eq!(server.web_path().as_deref(), Some(page.0.as_path()));
    }

    /// Requests sent by a raw client, so it can send what the egui client
    /// never would.
    mod requests {
        use super::*;
        use crate::protocol::request::RequestFailure;
        use crate::server::Request;

        /// How the server ended a request: the encoded answer, or the
        /// failure with its message.
        #[derive(Debug, PartialEq)]
        enum Outcome {
            Done(Vec<u8>),
            Failed(RequestFailure, String),
        }

        fn failed(failure: RequestFailure, message: &str) -> Outcome {
            Outcome::Failed(failure, message.to_owned())
        }

        impl Peer {
            fn request(&mut self, id: u64, type_id: u32, number: u32, payload: &[u8]) {
                let header = ClientHeader::Request(id, type_id, number, payload.len() as u32);
                self.send(header, payload);
            }

            /// The next `count` ends of requests, as `(id, number, outcome)`
            /// in the order they arrive.
            fn outcomes(&mut self, count: usize) -> Vec<(u64, u32, Outcome)> {
                let mut outcomes = Vec::new();
                while outcomes.len() < count {
                    let messages = match self.next(Duration::from_secs(5)) {
                        Event::Frame(messages) => messages,
                        Event::Closed(code) => panic!("connection closed: {code:?}"),
                        Event::Silent => panic!("only {outcomes:?} within 5s"),
                    };
                    for (header, payload) in messages {
                        match header {
                            ServerHeader::RequestDone(id, _, number, _) => {
                                outcomes.push((id, number, Outcome::Done(payload)));
                            }
                            ServerHeader::RequestFailed(id, number, failure, _) => {
                                let message = match failure {
                                    RequestFailure::NoHandler => String::new(),
                                    _ => postcard::from_bytes(&payload).unwrap(),
                                };
                                outcomes.push((id, number, Outcome::Failed(failure, message)));
                            }
                            _ => {}
                        }
                    }
                }
                assert_eq!(outcomes.len(), count, "more ends than expected");
                outcomes
            }
        }

        /// Starts `server` on a free port and connects a raw client.
        fn start(server: &StateServer) -> Peer {
            server.finalize().unwrap();
            let port = free_port();
            server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
            Peer::connect(port, None)
        }

        fn type_id<T: Typed>() -> u32 {
            T::get_type().get_hash()
        }

        /// The handler keeps answering after every `Request` handle is
        /// dropped, as long as its own handle lives.
        #[test]
        fn a_handler_outlives_the_request_handles() {
            if crate::test_support::isolated() {
                return;
            }
            let server = StateServer::new().unwrap();
            let request = Request::<u8, u8>::new(&server, "root.request").unwrap();
            let _handler = request.on_request(|n| n + 1);
            let id = request.id();
            drop(request);

            let mut peer = start(&server);
            peer.request(id, type_id::<u8>(), 1, &[4]);
            assert_eq!(peer.outcomes(1), [(id, 1, Outcome::Done(vec![5]))]);
            server.stop();
        }

        /// A request waiting for a worker is answered when its `Request`
        /// handle is dropped meanwhile, and with `NoHandler` when its handler
        /// is removed meanwhile.
        #[test]
        fn a_waiting_request_is_answered_after_its_handles_are_dropped() {
            if crate::test_support::isolated() {
                return;
            }
            let mut options = ServerOptions::new();
            options.signal_workers = 1;
            let server = StateServer::with_options(options).unwrap();
            let block = Request::<()>::new(&server, "root.block").unwrap();
            let kept = Request::<u8, u8>::new(&server, "root.kept").unwrap();
            let removed = Request::<u8, u8>::new(&server, "root.removed").unwrap();
            let barrier = Request::<()>::new(&server, "root.barrier").unwrap();
            let (started_tx, started) = mpsc::channel();
            let (release, release_rx) = mpsc::channel::<()>();
            let release_rx = Mutex::new(release_rx);
            let _blocking = block.on_request(move |()| {
                started_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            });
            let _kept = kept.on_request(|n| n + 1);
            let removed_handler = removed.on_request(|n| n + 1);
            let ids = [block.id(), kept.id(), removed.id(), barrier.id()];

            let mut peer = start(&server);
            // The only worker is busy with `block`, so the next two wait.
            peer.request(ids[0], type_id::<()>(), 1, &[]);
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            peer.request(ids[1], type_id::<u8>(), 1, &[4]);
            peer.request(ids[2], type_id::<u8>(), 1, &[4]);
            // Answered by the reader, so both requests before it arrived.
            peer.request(ids[3], type_id::<()>(), 1, &[]);
            assert_eq!(
                peer.outcomes(1),
                [(ids[3], 1, failed(RequestFailure::NoHandler, ""))]
            );

            drop(kept);
            drop(removed);
            drop(removed_handler);
            release.send(()).unwrap();
            let mut outcomes = peer.outcomes(3);
            outcomes.sort_by_key(|(id, ..)| ids.iter().position(|known| known == id));
            assert_eq!(
                outcomes,
                [
                    (ids[0], 1, Outcome::Done(Vec::new())),
                    (ids[1], 1, Outcome::Done(vec![5])),
                    (ids[2], 1, failed(RequestFailure::NoHandler, "")),
                ]
            );
            server.stop();
        }

        /// A request for an id the server does not know is answered with
        /// a protocol failure, as the layouts are checked only when the
        /// server is given a version.
        #[test]
        fn a_request_for_an_unknown_id_is_a_protocol_failure() {
            if crate::test_support::isolated() {
                return;
            }
            let server = StateServer::new().unwrap();
            let mut peer = start(&server);
            peer.request(17, type_id::<u8>(), 3, &[0]);
            assert_eq!(
                peer.outcomes(1),
                [(
                    17,
                    3,
                    failed(RequestFailure::Protocol, "Request with id 17 not found")
                )]
            );
            server.stop();
        }

        /// A request whose value does not decode is a protocol failure, and
        /// the handler does not run.
        #[test]
        fn a_request_that_does_not_decode_is_a_protocol_failure() {
            if crate::test_support::isolated() {
                return;
            }
            let server = StateServer::new().unwrap();
            let request = Request::<String, String>::new(&server, "root.request").unwrap();
            let _handler = request.on_request(|_| -> String { panic!("the handler ran") });
            let mut peer = start(&server);
            // A string of five bytes with one.
            peer.request(request.id(), type_id::<String>(), 2, &[5, b'a']);
            let (id, number, outcome) = peer.outcomes(1).pop().unwrap();
            assert_eq!((id, number), (request.id(), 2));
            match outcome {
                Outcome::Failed(RequestFailure::Protocol, message) => assert!(
                    message.starts_with("the request could not be decoded: "),
                    "{message}"
                ),
                outcome => panic!("expected a protocol failure, got {outcome:?}"),
            }
            server.stop();
        }

        /// A long rejection reason reaches the client cut to 4096 bytes.
        #[test]
        fn a_long_rejection_reason_is_cut() {
            if crate::test_support::isolated() {
                return;
            }
            let server = StateServer::new().unwrap();
            let request = Request::<u8, u8>::new(&server, "root.request").unwrap();
            let _handler = request.on_request(|_| Err("é".repeat(VALUE_MAX_SIZE).into()));
            let mut peer = start(&server);
            peer.request(request.id(), type_id::<u8>(), 1, &[0]);
            match peer.outcomes(1).pop().unwrap().2 {
                Outcome::Failed(RequestFailure::Rejected, reason) => {
                    assert!(reason.len() <= 4096, "{}", reason.len());
                    assert!(reason.ends_with("é…"), "{reason}");
                }
                outcome => panic!("expected a rejection, got {outcome:?}"),
            }
            server.stop();
        }

        /// Serializes as an error, so it is never sent.
        struct Unencodable;

        impl Serialize for Unencodable {
            fn serialize<S: serde::Serializer>(
                &self,
                _: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("cannot be encoded"))
            }
        }

        // SAFETY: never serialized successfully, so no value ever has to
        // match the description.
        unsafe impl Typed for Unencodable {
            fn get_type() -> ObjectType {
                ObjectType::U8
            }
        }

        /// An answer that cannot be sent fails the request once, with a
        /// handler error.
        #[test]
        fn an_answer_that_cannot_be_sent_fails_the_request_once() {
            if crate::test_support::isolated() {
                return;
            }
            let mut options = ServerOptions::new();
            options.signal_workers = 1;
            let server = StateServer::with_options(options).unwrap();
            let oversized = Request::<u8, String>::new(&server, "root.oversized").unwrap();
            let unencodable = Request::<u8, Unencodable>::new(&server, "root.unencodable").unwrap();
            let ping = Request::<()>::new(&server, "root.ping").unwrap();
            let _handlers = (
                oversized.on_request(|_| "x".repeat(VALUE_MAX_SIZE)),
                unencodable.on_request(|_| Unencodable),
                ping.on_request(|()| ()),
            );

            let mut peer = start(&server);
            for request in [oversized.id(), unencodable.id()] {
                peer.request(request, type_id::<u8>(), 1, &[0]);
                let (id, number, outcome) = peer.outcomes(1).pop().unwrap();
                assert_eq!((id, number), (request, 1));
                match outcome {
                    Outcome::Failed(RequestFailure::Handler, message) => assert!(
                        message.starts_with("the answer could not be sent: "),
                        "{message}"
                    ),
                    outcome => panic!("expected a handler error, got {outcome:?}"),
                }
                // The only worker sent everything for the request before it
                // took this one, so a second failure would come first.
                peer.request(ping.id(), type_id::<()>(), 1, &[]);
                assert_eq!(
                    peer.outcomes(1),
                    [(ping.id(), 1, Outcome::Done(Vec::new()))]
                );
            }
            server.stop();
        }
    }

    mod queries {
        use super::*;
        use crate::protocol::query::QueryFailure;
        use crate::server::{Query, QueryError, Signal};

        type Asked<T> = mpsc::Receiver<std::result::Result<T, QueryError>>;

        /// What the server sent about questions, in order.
        #[derive(Debug, PartialEq)]
        enum Seen {
            Repaint,
            Question(u64, u32, Vec<u8>),
            Withdraw(u64, u32),
        }

        impl Peer {
            fn answer(&mut self, id: u64, type_id: u32, number: u32, payload: &[u8]) {
                let header = ClientHeader::QueryAnswer(id, type_id, number, payload.len() as u32);
                self.send(header, payload);
            }

            fn fail(&mut self, id: u64, number: u32, failure: QueryFailure, message: &str) {
                let payload = match failure {
                    QueryFailure::TooLarge => Vec::new(),
                    QueryFailure::Protocol => postcard::to_stdvec(message).unwrap(),
                };
                let header = ClientHeader::QueryFailed(id, number, failure, payload.len() as u32);
                self.send(header, &payload);
            }

            /// Reads until a question arrives, and returns what was seen.
            fn until_question(&mut self) -> Vec<Seen> {
                let mut seen = Vec::new();
                loop {
                    let messages = match self.next(Duration::from_secs(5)) {
                        Event::Frame(messages) => messages,
                        Event::Closed(code) => panic!("connection closed: {code:?}"),
                        Event::Silent => panic!("no question within 5s: {seen:?}"),
                    };
                    for (header, payload) in messages {
                        match header {
                            ServerHeader::Update(_) => seen.push(Seen::Repaint),
                            ServerHeader::Query(id, _, number, _) => {
                                seen.push(Seen::Question(id, number, payload));
                            }
                            ServerHeader::QueryWithdraw(id, number) => {
                                seen.push(Seen::Withdraw(id, number));
                            }
                            _ => {}
                        }
                    }
                    if matches!(seen.last(), Some(Seen::Question(..))) {
                        return seen;
                    }
                }
            }

            /// The number of the next question.
            fn question(&mut self) -> u32 {
                match self.until_question().pop() {
                    Some(Seen::Question(_, number, _)) => number,
                    _ => unreachable!(),
                }
            }

            /// Whether a question or a withdrawal arrives within `within`.
            fn hears_of_questions(&mut self, within: Duration) -> bool {
                let deadline = Instant::now() + within;
                while Instant::now() < deadline {
                    if let Event::Frame(messages) = self.next(Duration::from_millis(50))
                        && messages.iter().any(|(header, _)| {
                            matches!(
                                header,
                                ServerHeader::Query(..) | ServerHeader::QueryWithdraw(..)
                            )
                        })
                    {
                        return true;
                    }
                }
                false
            }
        }

        fn start(server: &StateServer) -> (Peer, u16) {
            server.finalize().unwrap();
            let port = free_port();
            server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
            (Peer::connect(port, None), port)
        }

        fn type_id<T: Typed>() -> u32 {
            T::get_type().get_hash()
        }

        /// Asks `question` on another thread once a client is connected.
        fn ask<T>(query: &Query<String, T>, question: &str) -> Asked<T>
        where
            T: for<'a> Deserialize<'a> + Typed + Send + 'static,
        {
            let (query, question) = (query.clone(), question.to_owned());
            let (sender, receiver) = mpsc::channel();
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let result = loop {
                    match query.ask(question.clone(), None) {
                        Err(QueryError::NotConnected) if Instant::now() < deadline => {
                            thread::yield_now();
                        }
                        result => break result,
                    }
                };
                let _ = sender.send(result);
            });
            receiver
        }

        fn result<T>(asked: &Asked<T>) -> std::result::Result<T, QueryError> {
            asked.recv_timeout(Duration::from_secs(5)).unwrap()
        }

        /// The question follows the initial sync and its repaint, and the
        /// answer to it returns from `ask`; one with another number is
        /// dropped.
        #[test]
        fn a_question_follows_the_sync_and_is_answered() {
            if crate::test_support::isolated() {
                return;
            }
            let server = StateServer::new().unwrap();
            let _value = crate::server::Value::new(&server, "root.value", 5_i32, false).unwrap();
            let query = Query::<String, bool>::new(&server, "root.query", 1).unwrap();
            let asked = ask(&query, "sure?");
            let (mut peer, _) = start(&server);

            let seen = peer.until_question();
            let question = postcard::to_stdvec("sure?").unwrap();
            assert_eq!(
                seen,
                [Seen::Repaint, Seen::Question(query.id(), 1, question)]
            );
            assert!(query.is_busy());
            peer.answer(query.id(), type_id::<bool>(), 2, &[1]);
            thread::sleep(Duration::from_millis(50));
            assert!(asked.try_recv().is_err(), "a wrong number was taken");
            peer.answer(query.id(), type_id::<bool>(), 1, &[1]);
            assert_eq!(result(&asked), Ok(true));
            assert!(!query.is_busy());
            server.stop();
        }

        #[test]
        fn failures_of_the_client_reach_ask() {
            if crate::test_support::isolated() {
                return;
            }
            let server = StateServer::new().unwrap();
            let query = Query::<String, String>::new(&server, "root.query", 1).unwrap();
            let (mut peer, _) = start(&server);

            let asked = ask(&query, "a");
            let number = peer.question();
            peer.fail(query.id(), number, QueryFailure::TooLarge, "");
            assert_eq!(result(&asked), Err(QueryError::TooLarge));

            let asked = ask(&query, "b");
            let number = peer.question();
            peer.fail(query.id(), number, QueryFailure::Protocol, "cannot decode");
            assert_eq!(
                result(&asked),
                Err(QueryError::Protocol("cannot decode".to_owned()))
            );

            // A long message is cut by the server, whatever the client sent.
            let asked = ask(&query, "long");
            let number = peer.question();
            peer.fail(
                query.id(),
                number,
                QueryFailure::Protocol,
                &"x".repeat(10_000),
            );
            match result(&asked) {
                Err(QueryError::Protocol(message)) => {
                    assert_eq!(message.len(), crate::protocol::MAX_FAILURE_MESSAGE);
                }
                other => panic!("expected a protocol error, got {other:?}"),
            }

            // An answer that does not decode is a protocol error.
            let asked = ask(&query, "c");
            let number = peer.question();
            peer.answer(query.id(), type_id::<String>(), number, &[5, b'a']);
            assert!(matches!(
                result(&asked),
                Err(QueryError::Protocol(message))
                    if message.starts_with("the answer could not be decoded")
            ));
            server.stop();
        }

        /// A timeout too long for the clock waits without end instead of
        /// panicking.
        #[test]
        fn a_huge_timeout_does_not_panic() {
            if crate::test_support::isolated() {
                return;
            }
            let server = StateServer::new().unwrap();
            let query = Query::<String, bool>::new(&server, "root.query", 1).unwrap();
            server.finalize().unwrap();
            assert_eq!(
                query.ask("a".to_owned(), Some(Duration::MAX)),
                Err(QueryError::NotConnected)
            );

            let port = free_port();
            server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
            let mut peer = Peer::connect(port, None);
            wait("connected", || server.is_connected());
            let (sender, asked) = mpsc::channel();
            let asking = query.clone();
            thread::spawn(move || {
                let _ = sender.send(asking.ask("b".to_owned(), Some(Duration::MAX)));
            });
            let number = peer.question();
            peer.answer(query.id(), type_id::<bool>(), number, &[1]);
            assert_eq!(result(&asked), Ok(true));
            server.stop();
        }

        #[test]
        fn a_disconnect_ends_the_question() {
            if crate::test_support::isolated() {
                return;
            }
            let server = StateServer::new().unwrap();
            let query = Query::<String, bool>::new(&server, "root.query", 1).unwrap();
            let (mut peer, _) = start(&server);
            let asked = ask(&query, "a");
            peer.question();
            peer.close();
            assert_eq!(result(&asked), Err(QueryError::Disconnected));
            assert!(!query.is_busy());
            server.stop();
        }

        /// The questions end before `on_disconnect` runs: it sees no busy
        /// query, and a `cancel()` there does not turn `Disconnected` into
        /// `Cancelled`.
        #[test]
        fn on_disconnect_runs_after_the_questions_end() {
            if crate::test_support::isolated() {
                return;
            }
            let server = StateServer::new().unwrap();
            let query = Query::<String, bool>::new(&server, "root.query", 1).unwrap();
            let (sender, busy) = mpsc::channel();
            let watched = query.clone();
            let _on_disconnect = server.on_disconnect(move |_| {
                let _ = sender.send(watched.is_busy());
                watched.cancel();
            });
            let (mut peer, _) = start(&server);
            let asked = ask(&query, "a");
            peer.question();
            peer.close();
            assert_eq!(result(&asked), Err(QueryError::Disconnected));
            assert!(!busy.recv_timeout(Duration::from_secs(5)).unwrap());
            server.stop();
        }

        /// A takeover ends the first client's question, and the second
        /// client never sees it.
        #[test]
        fn a_takeover_ends_the_question_of_the_first_client() {
            if crate::test_support::isolated() {
                return;
            }
            let server = StateServer::new().unwrap();
            let query = Query::<String, bool>::new(&server, "root.query", 1).unwrap();
            let (mut first, port) = start(&server);
            let asked = ask(&query, "a");
            first.question();
            let mut second = Peer::connect(port, None);
            assert_eq!(result(&asked), Err(QueryError::Disconnected));
            assert!(!second.hears_of_questions(Duration::from_millis(300)));
            assert!(!query.is_busy());
            server.stop();
        }

        /// An answer for an id the server does not know is logged, and the
        /// connection goes on.
        #[test]
        fn an_answer_for_an_unknown_id_is_logged() {
            if crate::test_support::isolated() {
                return;
            }
            let error = crate::test_support::server_logs(log::Level::Error);
            let server = StateServer::new().unwrap();
            let query = Query::<String, bool>::new(&server, "root.query", 1).unwrap();
            let (mut peer, _) = start(&server);
            peer.answer(17, type_id::<bool>(), 1, &[1]);
            let logged = error.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(logged.contains("Query with id 17 not found"), "{logged}");

            let asked = ask(&query, "a");
            let number = peer.question();
            peer.answer(query.id(), type_id::<bool>(), number, &[0]);
            assert_eq!(result(&asked), Ok(false));
            server.stop();
        }

        /// A failure the client reports for a question of `send()` is
        /// logged as an error, and the turn goes on.
        #[test]
        fn a_failure_of_a_sent_question_is_logged() {
            if crate::test_support::isolated() {
                return;
            }
            let error = crate::test_support::server_logs(log::Level::Error);
            let server = StateServer::new().unwrap();
            let query = Query::<String, bool>::new(&server, "root.query", 1).unwrap();
            let (mut peer, _) = start(&server);
            wait("connected", || server.is_connected());
            assert!(query.send("notice".to_owned()));
            let number = peer.question();
            peer.fail(query.id(), number, QueryFailure::Protocol, "broken");
            let logged = error.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(
                logged.contains("root.query") && logged.contains("broken"),
                "{logged}"
            );
            assert!(query.send("next".to_owned()));
            server.stop();
        }

        /// The answer needs no worker: with the only one blocked in `ask`
        /// inside a callback, the answer still arrives.
        #[test]
        fn ask_inside_a_callback_gets_its_answer() {
            if crate::test_support::isolated() {
                return;
            }
            let mut options = ServerOptions::new();
            options.signal_workers = 1;
            let server = StateServer::with_options(options).unwrap();
            let query = Query::<String, bool>::new(&server, "root.query", 1).unwrap();
            let signal = Signal::<()>::new(&server, "root.signal", false).unwrap();
            let (sender, answered) = mpsc::channel();
            let asking = query.clone();
            let _handle = signal.connect(move |()| {
                let _ = sender.send(asking.ask("from a callback".to_owned(), None));
            });
            let (mut peer, _) = start(&server);
            wait("connected", || server.is_connected());

            let id = crate::hashing::generate_value_id("root.signal");
            peer.send(ClientHeader::Signal(id, type_id::<()>(), 0), &[]);
            let number = peer.question();
            peer.answer(query.id(), type_id::<bool>(), number, &[1]);
            assert_eq!(
                answered.recv_timeout(Duration::from_secs(5)).unwrap(),
                Ok(true)
            );
            server.stop();
        }
    }

    /// Connections with TLS.
    #[cfg(feature = "tls")]
    mod tls {
        use super::*;
        use crate::server_core::tls::tests::{certificate_der, pem_pair};
        use crate::test_support::https;
        use crate::{Client, Tls};

        fn tls_options() -> ServerOptions {
            let mut options = ServerOptions::new();
            options.tls = true;
            options
        }

        /// Starts a client in `mode` and returns once it connected or failed.
        fn connect(port: u16, mode: Option<Tls>) -> (ClientTestState, Client) {
            let mut builder = ClientBuilder::<ClientTestState>::new(egui::Context::default(), port);
            if let Some(mode) = mode {
                builder = builder.tls(mode);
            }
            let (state, client) = builder.build();
            client.connect();
            wait("connection attempt", || {
                matches!(
                    client.get_state(),
                    ConnectionState::Connected | ConnectionState::Failed
                )
            });
            (state, client)
        }

        fn expect_connected(server: &StateServer, port: u16, mode: Tls) {
            let (state, client) = connect(port, Some(mode.clone()));
            assert_eq!(
                client.get_state(),
                ConnectionState::Connected,
                "{mode:?}: {:?}",
                client.last_error()
            );
            wait("value", || state.value.get() == 731);
            client.disconnect();
            wait("disconnect", || !server.is_connected());
        }

        fn expect_failure(port: u16, mode: Option<Tls>) -> String {
            let (_state, client) = connect(port, mode);
            assert_eq!(client.get_state(), ConnectionState::Failed);
            client.last_error().unwrap()
        }

        /// Opens a WebSocket over TLS the way a browser page from `origin`
        /// would, and returns the status the server answered the upgrade with.
        fn secure_upgrade_from(port: u16, origin: &str) -> u16 {
            use tokio_rustls::rustls::{ClientConnection, StreamOwned};
            use tungstenite::client::IntoClientRequest;
            let (config, name) =
                crate::client::net::tls::client_config(&Tls::AcceptAny, "127.0.0.1").unwrap();
            let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            let stream = StreamOwned::new(ClientConnection::new(config, name).unwrap(), tcp);
            let mut request = format!("wss://127.0.0.1:{port}/ws")
                .into_client_request()
                .unwrap();
            request
                .headers_mut()
                .insert("Origin", origin.parse().unwrap());
            match tungstenite::client(request, stream) {
                Ok((_socket, response)) => response.status().as_u16(),
                Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response))) => {
                    response.status().as_u16()
                }
                Err(error) => panic!("unexpected handshake failure: {error:?}"),
            }
        }

        #[test]
        fn native_clients_connect_in_each_mode() {
            if crate::test_support::isolated() {
                return;
            }
            let (server, _value, port) = server(tls_options(), None);
            let fingerprint = server.tls_fingerprint().unwrap();

            expect_connected(&server, port, Tls::AcceptAny);
            expect_connected(&server, port, fingerprint.to_uppercase().parse().unwrap());

            let first = if fingerprint.starts_with('0') {
                "1"
            } else {
                "0"
            };
            let wrong = format!("{first}{}", &fingerprint[1..]);
            let error = expect_failure(port, Some(Tls::Fingerprint(wrong)));
            assert!(
                error.contains("does not match the fingerprint") && error.contains(&fingerprint),
                "{error}"
            );
            // The operating system does not trust a generated certificate.
            let error = expect_failure(port, Some(Tls::System));
            assert!(
                error.starts_with("Connecting to server at wss://"),
                "{error}"
            );
            let error = expect_failure(port, Some(Tls::Fingerprint("4f2a".into())));
            assert!(error.contains("64 hexadecimal digits"), "{error}");
            assert!(!server.is_connected());

            // The certificate stays the same across a restart.
            server.stop();
            server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
            assert_eq!(server.tls_fingerprint().as_ref(), Some(&fingerprint));
            expect_connected(&server, port, Tls::Fingerprint(fingerprint));
            server.stop();
        }

        /// The server's close reasons reach a client over TLS too.
        #[test]
        fn close_reasons_arrive_over_tls() {
            if crate::test_support::isolated() {
                return;
            }
            let (server, _value, port) = server(tls_options(), Some("secret"));
            let (_state, refused) = connect(port, Some(Tls::AcceptAny));
            assert_eq!(refused.last_reason(), Some(CloseReason::TokenRejected));

            let accepted = || {
                let (state, client) =
                    ClientBuilder::<ClientTestState>::new(egui::Context::default(), port)
                        .tls(Tls::AcceptAny)
                        .token("secret".to_string())
                        .build();
                client.connect();
                wait("connected", || {
                    client.get_state() == ConnectionState::Connected
                });
                (state, client)
            };
            let (_first_state, first) = accepted();
            let (_second_state, _second) = accepted();
            wait("replaced", || {
                first.get_state() == ConnectionState::Disconnected
            });
            assert_eq!(first.last_reason(), Some(CloseReason::Replaced));
            server.stop();
        }

        #[test]
        fn plain_and_tls_peers_refuse_each_other() {
            if crate::test_support::isolated() {
                return;
            }
            let (secure, _value, port) = server(tls_options(), None);
            let error = expect_failure(port, None);
            assert!(error.contains("the server requires TLS"), "{error}");
            assert_eq!(upgrade_from(port, &format!("http://127.0.0.1:{port}")), 426);
            assert!(!secure.is_connected());
            secure.stop();

            let (plain, _value, port) = server(ServerOptions::new(), None);
            assert_eq!(plain.tls_fingerprint(), None);
            let error = expect_failure(port, Some(Tls::AcceptAny));
            assert!(error.contains("TLS"), "{error}");
            plain.stop();

            // A server that serves a page answers with a plain HTTP error.
            let page = WebDir::new("page");
            let (plain, _value, port) = server(web_options(&page), None);
            plain.start_web().unwrap();
            let error = expect_failure(port, Some(Tls::AcceptAny));
            assert!(error.contains("the server does not use TLS"), "{error}");
            plain.stop();
        }

        #[test]
        fn pages_are_served_over_tls_and_plain_requests_redirected() {
            if crate::test_support::isolated() {
                return;
            }
            let page = WebDir::new("secure page");
            let mut options = web_options(&page);
            options.tls = true;
            let (server, _value, port) = server(options, None);
            server.start_web().unwrap();

            let response = https(port, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
            let response = String::from_utf8(response).unwrap();
            assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
            assert!(response.ends_with("secure page"), "{response}");

            let response = get(port, "/app.wasm?v=2");
            assert!(response.starts_with("HTTP/1.1 307"), "{response}");
            assert!(
                response.contains("\r\nLocation: https://localhost:80/app.wasm?v=2\r\n"),
                "{response}"
            );
            let request = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
            let response = http(port, &[request.as_bytes()]);
            assert!(
                response.contains(&format!("\r\nLocation: https://127.0.0.1:{port}/\r\n")),
                "{response}"
            );
            let response = http(port, &[b"POST / HTTP/1.1\r\nHost: localhost\r\n\r\n"]);
            assert!(response.starts_with("HTTP/1.1 426"), "{response}");

            // The page the server serves over TLS may connect; its plain
            // HTTP counterpart is another origin.
            let origin = format!("https://127.0.0.1:{port}");
            assert_eq!(secure_upgrade_from(port, &origin), 101);
            let origin = format!("http://127.0.0.1:{port}");
            assert_eq!(secure_upgrade_from(port, &origin), 403);
            server.stop();
        }

        /// Clients drop connections they did not use, often without the
        /// TLS closing message. That is no error, with or without a page.
        #[test]
        fn unused_tls_connections_are_not_reported() {
            if crate::test_support::isolated() {
                return;
            }
            let page = WebDir::new("page");
            let mut options = web_options(&page);
            options.tls = true;
            let port = free_port();
            let server = StateServer::with_options(options).unwrap();
            server.finalize().unwrap();
            let error = crate::test_support::server_logs(log::Level::Error);
            server.start_web().unwrap();
            server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();

            // The server sends session tickets right after the handshake. A
            // client that leaves them unread makes the system reset the
            // connection when it closes; one that read them closes it.
            for read_tickets in [false, true] {
                let mut unused = crate::test_support::tls_connect(port);
                // Completes the handshake without sending a request.
                while unused.conn.is_handshaking() {
                    unused.conn.complete_io(&mut unused.sock).unwrap();
                }
                thread::sleep(Duration::from_millis(100));
                if read_tickets {
                    unused
                        .sock
                        .set_read_timeout(Some(Duration::from_millis(100)))
                        .unwrap();
                    while unused
                        .conn
                        .complete_io(&mut unused.sock)
                        .is_ok_and(|(read, _)| read > 0)
                    {}
                }
                // Dropped without the TLS closing message.
                drop(unused);

                // The server noticed the closed connection and still serves.
                let response = https(port, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
                assert!(String::from_utf8_lossy(&response).ends_with("page"));
                let reported = error.recv_timeout(Duration::from_millis(500));
                assert!(
                    reported.is_err(),
                    "read tickets {read_tickets}: {reported:?}"
                );
            }
            server.stop();
        }

        #[test]
        fn supplied_certificates_are_presented() {
            if crate::test_support::isolated() {
                return;
            }
            let (cert, key) = pem_pair(&["pc-a.local"]);
            let files = WebDir::new("");
            std::fs::write(files.0.join("cert.pem"), &cert).unwrap();
            std::fs::write(files.0.join("key.pem"), &key).unwrap();
            let mut options = tls_options();
            options.tls_cert = Some(files.0.join("cert.pem"));
            options.tls_key = Some(files.0.join("key.pem"));
            let (server, _value, port) = server(options, None);

            let expected = crate::tls::hex(&crate::tls::fingerprint(&certificate_der(&cert)));
            assert_eq!(server.tls_fingerprint().as_ref(), Some(&expected));
            expect_connected(&server, port, Tls::Fingerprint(expected));
            server.stop();

            let mut options = tls_options();
            options.tls_cert = Some(files.0.join("cert.pem"));
            options.tls_key = Some(files.0.join("missing.pem"));
            let error = StateServer::with_options(options).err().unwrap();
            assert!(error.message().contains("missing.pem"), "{error}");
        }
    }
}

#[cfg(all(test, feature = "client"))]
#[path = "passive_connection_tests.rs"]
mod passive_connection_tests;
