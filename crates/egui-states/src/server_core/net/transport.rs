//! The frames a connection exchanges, apart from how they travel.
//!
//! The run loop takes connections from a [`Listener`] and reads and writes
//! their frames through [`FrameSource`] and [`FrameSink`], so the session code
//! does not depend on WebSockets over TCP. Tests drive it in memory.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt, stream::SplitSink, stream::SplitStream};
use tokio::net::TcpListener;
use tokio::time::{Instant, timeout_at};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::frame::{CloseFrame, coding::CloseCode};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

use crate::file_transfer::engine::Engine;
use crate::protocol::WEBSOCKET_MAX_SIZE;
use crate::protocol::close::Close;
use crate::server_core::http::download;
use crate::server_core::http::mounts::Routes;
use crate::server_core::http::origin::OriginPolicy;
use crate::server_core::http::web::{self, Dispatch};
#[cfg(feature = "tls")]
use crate::server_core::net::stream::Secured;
use crate::server_core::net::stream::Stream;
use crate::server_core::signals::SignalsManager;

/// A frame from the client.
pub(crate) enum Incoming {
    /// A frame of client messages.
    Binary(Bytes),
    /// A frame without messages, such as a pong. It still shows that the
    /// client is there.
    KeepAlive,
    /// The client closed the connection.
    Close,
}

/// A frame to the client.
pub(crate) enum Outgoing {
    /// A frame of server messages.
    Binary(Bytes),
    /// A heartbeat ping.
    Ping,
}

/// The frames a client sends.
pub(crate) trait FrameSource: Send + 'static {
    /// Waits for the next frame. An error describes a failed read or a frame
    /// the protocol does not use; `None` means the connection is gone.
    fn next_frame(&mut self) -> impl Future<Output = Option<Result<Incoming, String>>> + Send;
}

/// The frames sent to a client.
pub(crate) trait FrameSink: Send + 'static {
    /// Sends `frame`; the error describes why it could not be sent.
    fn send_frame(&mut self, frame: Outgoing) -> impl Future<Output = Result<(), String>> + Send;

    /// Closes the connection, ignoring failures. `close` tells the client
    /// why; `None` closes without a reason.
    fn close(&mut self, close: Option<Close>) -> impl Future<Output = ()> + Send;
}

/// The frame channel of a connection that has been opened.
pub(crate) struct Opened<L: Listener + ?Sized> {
    pub(crate) sink: L::Sink,
    pub(crate) source: L::Source,
    pub(crate) peer_addr: String,
}

/// What became of a connection that may have carried a plain HTTP request.
pub(crate) enum Served<C> {
    /// It asks to be opened as a frame channel.
    Connection(C),
    /// It claimed a browser download. The stream of its data runs for as
    /// long as the browser takes, unlike everything else before a handshake.
    Download(Pin<Box<dyn Future<Output = ()> + Send>>),
    /// It was answered, or it is gone.
    Done,
}

/// Where the run loop takes its connections from.
pub(crate) trait Listener: Send + 'static {
    /// A connection that has been accepted but not opened yet.
    type Connection: Send + 'static;
    type Source: FrameSource;
    type Sink: FrameSink;

    /// Waits for the next connection. The error describes a failed accept,
    /// after which the run loop pauses briefly.
    fn accept(&mut self) -> impl Future<Output = Result<Self::Connection, String>> + Send;

    /// While any website is served or browser downloads can arrive, answers plain
    /// HTTP requests on `connection`; the request head must arrive by
    /// `deadline`. Returns the connection when it asks to be opened, or the
    /// stream of the browser download it claimed.
    fn serve_web(
        connection: Self::Connection,
        routes: Arc<Routes>,
        transfers: &Engine,
        deadline: Instant,
        signals: &SignalsManager,
    ) -> impl Future<Output = Served<Self::Connection>> + Send;

    /// Opens the frame channel of `connection`, refusing pages `origins` does
    /// not allow.
    fn open(
        connection: Self::Connection,
        origins: &OriginPolicy,
        signals: &SignalsManager,
    ) -> impl Future<Output = Option<Opened<Self>>> + Send;
}

type WebSocket = WebSocketStream<Stream>;

/// Accepts TCP connections, which carry WebSockets and plain HTTP requests,
/// encrypted or not.
pub(crate) struct SocketListener {
    listener: TcpListener,
    /// Set when connections must speak TLS.
    #[cfg(feature = "tls")]
    tls: Option<tokio_rustls::TlsAcceptor>,
}

impl SocketListener {
    pub(crate) fn new(listener: TcpListener) -> Self {
        Self {
            listener,
            #[cfg(feature = "tls")]
            tls: None,
        }
    }

    /// Requires TLS on every connection when `tls` is set.
    #[cfg(feature = "tls")]
    pub(crate) fn with_tls(self, tls: Option<tokio_rustls::TlsAcceptor>) -> Self {
        Self { tls, ..self }
    }
}

/// A connection accepted by a [`SocketListener`].
pub(crate) struct SocketConnection {
    stream: Stream,
    /// Set until [`Listener::serve_web`] has completed the TLS handshake. It
    /// runs there, in the connection's own task and before its deadline,
    /// rather than in `accept`, which the run loop waits for.
    #[cfg(feature = "tls")]
    tls: Option<tokio_rustls::TlsAcceptor>,
}

impl SocketConnection {
    fn new(stream: Stream) -> Self {
        Self {
            stream,
            #[cfg(feature = "tls")]
            tls: None,
        }
    }
}

impl Listener for SocketListener {
    type Connection = SocketConnection;
    type Source = SplitStream<WebSocket>;
    type Sink = SplitSink<WebSocket, Message>;

    async fn accept(&mut self) -> Result<SocketConnection, String> {
        let (stream, _) = self
            .listener
            .accept()
            .await
            .map_err(|e| format!("accepting connection failed: {:?}", e))?;
        stream
            .set_nodelay(true)
            .map_err(|e| format!("failed to set TCP_NODELAY: {:?}", e))?;
        Ok(SocketConnection {
            stream: Stream::plain(stream),
            #[cfg(feature = "tls")]
            tls: self.tls.clone(),
        })
    }

    async fn serve_web(
        connection: SocketConnection,
        routes: Arc<Routes>,
        transfers: &Engine,
        deadline: Instant,
        signals: &SignalsManager,
    ) -> Served<SocketConnection> {
        #[cfg(feature = "tls")]
        let stream = match connection.tls {
            None => connection.stream,
            Some(acceptor) => match secure(connection.stream, &acceptor, deadline, signals).await {
                Some(stream) => stream,
                None => return Served::Done,
            },
        };
        #[cfg(not(feature = "tls"))]
        let stream = connection.stream;
        // Without a page or downloads, every connection is a WebSocket.
        let downloads = transfers.has_downloads();
        if routes.is_empty() && !downloads {
            return Served::Connection(SocketConnection::new(stream));
        }
        // Browsers abort downloads on navigation, so failures here are not
        // server errors.
        let report = |served: std::io::Result<()>, signals: &SignalsManager| {
            if let Err(error) = served {
                signals.debug(format_args!("serving HTTP failed: {error}"));
            }
        };
        match timeout_at(deadline, web::dispatch(stream)).await {
            Ok(Ok(Dispatch::WebSocket(stream))) => {
                Served::Connection(SocketConnection::new(stream))
            }
            Ok(Ok(Dispatch::Http(stream, request))) => {
                let served = if downloads && download::is_download(&request) {
                    match download::claim(stream, request, transfers).await {
                        Ok(Some(streaming)) => {
                            let signals = signals.clone();
                            return Served::Download(Box::pin(async move {
                                report(streaming.await, &signals);
                            }));
                        }
                        Ok(None) => Ok(()),
                        Err(error) => Err(error),
                    }
                } else if !routes.is_empty() {
                    web::serve(stream, request, routes).await
                } else {
                    download::not_found(stream, request).await
                };
                report(served, signals);
                Served::Done
            }
            // Browsers open speculative connections that may stay idle and be
            // closed unused, so these are not reported.
            Ok(Ok(Dispatch::Closed)) | Err(_) => Served::Done,
            Ok(Err(e)) => {
                signals.warning(format_args!("reading request failed: {e}"));
                Served::Done
            }
        }
    }

    async fn open(
        connection: SocketConnection,
        origins: &OriginPolicy,
        signals: &SignalsManager,
    ) -> Option<Opened<Self>> {
        #[cfg(feature = "tls")]
        debug_assert!(
            connection.tls.is_none(),
            "serve_web completes the TLS handshake"
        );
        let stream = connection.stream;
        let mut websocket_config = WebSocketConfig::default();
        websocket_config.max_message_size = Some(WEBSOCKET_MAX_SIZE);
        websocket_config.max_frame_size = Some(WEBSOCKET_MAX_SIZE);
        // Refuse the upgrade of a page that may not connect before the protocol
        // handshake, so it never reaches the token check or the current client.
        let mut rejection = None;
        // tungstenite fixes the callback's error type.
        #[allow(clippy::result_large_err)]
        let check_origin = |request: &Request, response: Response| {
            origins
                .check(request.headers())
                .map(|()| response)
                .map_err(|reason| {
                    rejection = Some(reason);
                    let mut forbidden = ErrorResponse::new(Some(
                        "This page may not connect to the state server.\n".to_string(),
                    ));
                    *forbidden.status_mut() = StatusCode::FORBIDDEN;
                    forbidden
                })
        };
        let accepted = tokio_tungstenite::accept_hdr_async_with_config(
            stream,
            check_origin,
            Some(websocket_config),
        )
        .await;
        let websocket = match accepted {
            Ok(ws) => ws,
            Err(e) => {
                match rejection {
                    Some(reason) => signals.warning(format_args!("rejected connection: {reason}")),
                    None => signals.warning(format_args!("websocket handshake failed: {e}")),
                }
                return None;
            }
        };

        let peer_addr = websocket
            .get_ref()
            .peer_addr()
            .map_or("".to_string(), |addr| addr.to_string());
        let (sink, source) = websocket.split();
        Some(Opened {
            sink,
            source,
            peer_addr,
        })
    }
}

/// Completes the TLS handshake of a new connection by `deadline`.
///
/// A plain connection is answered here and yields `None`, as does one whose
/// handshake fails.
#[cfg(feature = "tls")]
async fn secure(
    stream: Stream,
    acceptor: &tokio_rustls::TlsAcceptor,
    deadline: Instant,
    signals: &SignalsManager,
) -> Option<Stream> {
    let peer = stream
        .peer_addr()
        .map_or(String::new(), |addr| addr.to_string());
    match timeout_at(deadline, stream.secure(acceptor)).await {
        Ok(Ok(Secured::Tls(stream))) => Some(stream),
        Ok(Ok(Secured::Plain(stream))) => {
            match timeout_at(deadline, web::refuse_plain(stream)).await {
                Ok(Ok(web::Refused::RequiresTls)) => signals.warning(format_args!(
                    "refused a connection without TLS from {peer}; the server requires TLS"
                )),
                // A browser that opened the http:// address, sent on to https://.
                Ok(Ok(web::Refused::Redirected | web::Refused::Closed)) => {}
                Ok(Err(_)) | Err(_) => {}
            }
            None
        }
        Ok(Ok(Secured::Closed)) | Err(_) => None,
        // A browser aborts the first handshake with an untrusted certificate
        // to show its warning, so a failed handshake is routine.
        Ok(Err(error)) => {
            signals.debug(format_args!("TLS handshake with {peer} failed: {error}"));
            None
        }
    }
}

impl FrameSource for SplitStream<WebSocket> {
    async fn next_frame(&mut self) -> Option<Result<Incoming, String>> {
        let frame = match StreamExt::next(self).await? {
            Ok(frame) => frame,
            Err(e) => return Some(Err(format!("Reading message from client failed: {:?}", e))),
        };
        Some(match frame {
            Message::Binary(data) => Ok(Incoming::Binary(data)),
            // tungstenite answers pings itself.
            Message::Ping(_) | Message::Pong(_) => Ok(Incoming::KeepAlive),
            Message::Close(_) => Ok(Incoming::Close),
            Message::Text(_) => Err("Received text message, expected binary".to_string()),
            Message::Frame(_) => Err("Received frame message, expected binary".to_string()),
        })
    }
}

impl FrameSink for SplitSink<WebSocket, Message> {
    async fn send_frame(&mut self, frame: Outgoing) -> Result<(), String> {
        let message = match frame {
            Outgoing::Binary(data) => Message::Binary(data),
            Outgoing::Ping => Message::Ping(Bytes::new()),
        };
        SinkExt::send(self, message)
            .await
            .map_err(|e| format!("{:?}", e))
    }

    async fn close(&mut self, close: Option<Close>) {
        if let Some(close) = close {
            let frame = CloseFrame {
                code: CloseCode::from(close.code),
                reason: close.reason.into(),
            };
            // The close below then only flushes the frame and ends the stream.
            let _ = SinkExt::send(self, Message::Close(Some(frame))).await;
        }
        let _ = SinkExt::close(self).await;
    }
}

/// Connections that travel through channels, for tests of the run loop.
#[cfg(test)]
pub(crate) mod memory {
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

    use super::*;

    /// Accepts the connections made with [`MemoryConnector::connect`].
    pub(crate) struct MemoryListener(UnboundedReceiver<MemoryConnection>);

    /// Makes connections to a [`MemoryListener`].
    #[derive(Clone)]
    pub(crate) struct MemoryConnector(UnboundedSender<MemoryConnection>);

    pub(crate) struct MemoryConnection {
        sink: MemorySink,
        source: MemorySource,
    }

    pub(crate) struct MemorySource(UnboundedReceiver<Incoming>);

    pub(crate) struct MemorySink {
        frames: UnboundedSender<Outgoing>,
        closed: Arc<parking_lot::Mutex<Option<Close>>>,
        /// When set, every frame waits for a permit, which the test gives
        /// out to let frames through.
        gate: Option<Arc<tokio::sync::Semaphore>>,
    }

    /// The client end of an in-memory connection. Dropping it closes the
    /// connection as a lost socket would.
    pub(crate) struct MemoryClient {
        pub(crate) frames: UnboundedReceiver<Outgoing>,
        pub(crate) send: UnboundedSender<Incoming>,
        closed: Arc<parking_lot::Mutex<Option<Close>>>,
    }

    impl MemoryClient {
        /// The reason the server closed the connection with, if it gave one.
        pub(crate) fn close_reason(&self) -> Option<Close> {
            self.closed.lock().clone()
        }

        /// Waits until the server drops the connection and returns the
        /// reason it gave, skipping any frames still queued.
        pub(crate) async fn closed(&mut self) -> Option<Close> {
            while self.frames.recv().await.is_some() {}
            self.close_reason()
        }
    }

    pub(crate) fn listener() -> (MemoryListener, MemoryConnector) {
        let (connector, listener) = unbounded_channel();
        (MemoryListener(listener), MemoryConnector(connector))
    }

    /// One connection, opened as the run loop opens it.
    pub(crate) async fn pair() -> (MemoryClient, Opened<MemoryListener>) {
        let (mut listener, connector) = listener();
        let client = connector.connect().unwrap();
        let connection = listener.accept().await.unwrap();
        let opened =
            MemoryListener::open(connection, &OriginPolicy::default(), &SignalsManager::new())
                .await
                .unwrap();
        (client, opened)
    }

    impl MemoryConnector {
        /// Opens a connection; `None` once the listener is gone.
        pub(crate) fn connect(&self) -> Option<MemoryClient> {
            self.connect_with(None)
        }

        /// Opens a connection whose frames each wait for a permit of the
        /// returned gate.
        pub(crate) fn connect_gated(&self) -> Option<(MemoryClient, Arc<tokio::sync::Semaphore>)> {
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            Some((self.connect_with(Some(gate.clone()))?, gate))
        }

        fn connect_with(&self, gate: Option<Arc<tokio::sync::Semaphore>>) -> Option<MemoryClient> {
            let (to_server, from_client) = unbounded_channel();
            let (to_client, from_server) = unbounded_channel();
            let closed = Arc::new(parking_lot::Mutex::new(None));
            let connection = MemoryConnection {
                sink: MemorySink {
                    frames: to_client,
                    closed: closed.clone(),
                    gate,
                },
                source: MemorySource(from_client),
            };
            self.0.send(connection).ok()?;
            Some(MemoryClient {
                frames: from_server,
                send: to_server,
                closed,
            })
        }
    }

    impl Listener for MemoryListener {
        type Connection = MemoryConnection;
        type Source = MemorySource;
        type Sink = MemorySink;

        async fn accept(&mut self) -> Result<MemoryConnection, String> {
            match self.0.recv().await {
                Some(connection) => Ok(connection),
                // No connector is left, so no connection will come.
                None => std::future::pending().await,
            }
        }

        async fn serve_web(
            connection: MemoryConnection,
            _routes: Arc<Routes>,
            _transfers: &Engine,
            _deadline: Instant,
            _signals: &SignalsManager,
        ) -> Served<MemoryConnection> {
            Served::Connection(connection)
        }

        async fn open(
            connection: MemoryConnection,
            _origins: &OriginPolicy,
            _signals: &SignalsManager,
        ) -> Option<Opened<Self>> {
            Some(Opened {
                sink: connection.sink,
                source: connection.source,
                peer_addr: "memory".to_string(),
            })
        }
    }

    impl FrameSource for MemorySource {
        async fn next_frame(&mut self) -> Option<Result<Incoming, String>> {
            self.0.recv().await.map(Ok)
        }
    }

    impl FrameSink for MemorySink {
        async fn send_frame(&mut self, frame: Outgoing) -> Result<(), String> {
            if let Some(gate) = &self.gate {
                gate.acquire()
                    .await
                    .map_err(|_| "the gate is closed".to_string())?
                    .forget();
            }
            self.frames
                .send(frame)
                .map_err(|_| "the client is gone".to_string())
        }

        async fn close(&mut self, close: Option<Close>) {
            if close.is_some() {
                *self.closed.lock() = close;
            }
        }
    }
}
