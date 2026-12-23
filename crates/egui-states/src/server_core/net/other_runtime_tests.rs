//! A connection that the server runtime accepted, read and written from a
//! current-thread runtime on a thread of its own, as a passive client's
//! thread does: over real TCP, and over TLS with the `tls` feature.
//!
//! The socket stays registered with the server runtime's I/O driver, which
//! only delivers readiness; the frames are written and read on the other
//! thread. These tests check that this works while the server runtime's
//! workers are busy, and what happens when the server runtime is shut down
//! first or a send is cancelled in the middle of a frame.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::runtime::{Builder, Runtime};
use tokio_tungstenite::tungstenite::Message;

use crate::file_transfer::engine::{Engine, Side};
use crate::server_core::http::origin::OriginPolicy;
use crate::server_core::net::socket_reader::{ClientMessage, SocketReader};
use crate::server_core::net::transport::{
    FrameSink, Listener, Opened, Outgoing, Served, SocketListener,
};
use crate::server_core::signals::SignalsManager;

type Sink = <SocketListener as Listener>::Sink;
type Source = <SocketListener as Listener>::Source;

/// The server runtime, built as the server builds it.
fn server_runtime() -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_io()
        .enable_time()
        .build()
        .unwrap()
}

/// The runtime of a passive thread: time only, no I/O driver of its own.
fn thread_runtime() -> Runtime {
    Builder::new_current_thread().enable_time().build().unwrap()
}

/// Keeps the server runtime's workers busy with tasks that work in short
/// slices and yield in between, as a loaded server does.
fn keep_busy(runtime: &Runtime, stop: &Arc<AtomicBool>) {
    for _ in 0..4 {
        let stop = stop.clone();
        runtime.spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                let slice = Instant::now();
                while slice.elapsed() < Duration::from_micros(200) {
                    std::hint::spin_loop();
                }
                tokio::task::yield_now().await;
            }
        });
    }
}

/// The TLS acceptor of a generated certificate.
#[cfg(feature = "tls")]
fn acceptor() -> tokio_rustls::TlsAcceptor {
    use crate::server_core::server::TlsSettings;
    use crate::server_core::tls::TlsIdentity;

    let settings = TlsSettings {
        enabled: true,
        cert: None,
        key: None,
    };
    let Ok(Some(identity)) = TlsIdentity::from_settings(&settings) else {
        panic!("no TLS identity");
    };
    identity.acceptor
}

/// Accepts one connection on `runtime` and opens it, as the run loop does;
/// the client side is opened on a thread of its own.
fn connect(runtime: &Runtime, secure: bool) -> (Opened<SocketListener>, ClientSocket) {
    let listener = {
        let _guard = runtime.enter();
        let std_listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        std_listener.set_nonblocking(true).unwrap();
        tokio::net::TcpListener::from_std(std_listener).unwrap()
    };
    let port = listener.local_addr().unwrap().port();
    #[allow(unused_mut)]
    let mut listener = SocketListener::new(listener);
    #[cfg(feature = "tls")]
    if secure {
        listener = listener.with_tls(Some(acceptor()));
    }
    #[cfg(not(feature = "tls"))]
    assert!(!secure, "TLS needs the `tls` feature");
    let opened = runtime.spawn(async move {
        let mut listener = listener;
        let connection = listener.accept().await.unwrap();
        let signals = SignalsManager::new();
        let engine = Engine::new(Side::Server, None);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let Served::Connection(connection) =
            SocketListener::serve_web(connection, Arc::default(), &engine, deadline, &signals)
                .await
        else {
            panic!("the connection was not opened");
        };
        SocketListener::open(connection, &OriginPolicy::default(), &signals)
            .await
            .unwrap()
    });
    let client = ClientSocket::connect(port, secure);
    let opened = runtime.block_on(opened).unwrap();
    (opened, client)
}

/// The client end, served by a runtime on a thread of its own.
struct ClientSocket {
    runtime: Runtime,
    socket: Option<ClientWs>,
}

#[cfg(feature = "tls")]
type ClientStream = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

enum ClientWs {
    Plain(Box<tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>>),
    #[cfg(feature = "tls")]
    Secure(Box<tokio_tungstenite::WebSocketStream<ClientStream>>),
}

impl ClientSocket {
    fn connect(port: u16, secure: bool) -> Self {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let socket = runtime.block_on(async move {
            let stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap();
            let url = format!("ws://127.0.0.1:{port}/ws");
            if !secure {
                let (ws, _) = tokio_tungstenite::client_async(url, stream).await.unwrap();
                return ClientWs::Plain(Box::new(ws));
            }
            #[cfg(feature = "tls")]
            {
                let stream = tls_connector()
                    .connect("localhost".try_into().unwrap(), stream)
                    .await
                    .unwrap();
                let (ws, _) = tokio_tungstenite::client_async(url, stream).await.unwrap();
                ClientWs::Secure(Box::new(ws))
            }
            #[cfg(not(feature = "tls"))]
            unreachable!()
        });
        Self {
            runtime,
            socket: Some(socket),
        }
    }

    /// Reads the next message; `None` once the connection ended.
    fn read(&mut self, within: Duration) -> Option<Message> {
        let socket = self.socket.as_mut()?;
        self.runtime.block_on(async {
            let next = match socket {
                ClientWs::Plain(ws) => tokio::time::timeout(within, ws.next()).await,
                #[cfg(feature = "tls")]
                ClientWs::Secure(ws) => tokio::time::timeout(within, ws.next()).await,
            };
            match next {
                Ok(Some(Ok(message))) => Some(message),
                Ok(Some(Err(_)) | None) => None,
                Err(_) => panic!("the client read nothing within {within:?}"),
            }
        })
    }

    fn send(&mut self, data: Vec<u8>) {
        let socket = self.socket.as_mut().unwrap();
        self.runtime.block_on(async {
            match socket {
                ClientWs::Plain(ws) => ws.send(Message::Binary(data.into())).await.unwrap(),
                #[cfg(feature = "tls")]
                ClientWs::Secure(ws) => ws.send(Message::Binary(data.into())).await.unwrap(),
            }
        });
    }
}

/// A TLS connector that accepts the generated certificate.
#[cfg(feature = "tls")]
fn tls_connector() -> tokio_rustls::TlsConnector {
    use tokio_rustls::rustls::client::danger::{
        HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
    };
    use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use tokio_rustls::rustls::{ClientConfig, DigitallySignedStruct, Error, SignatureScheme};

    #[derive(Debug)]
    struct AcceptAny;

    impl ServerCertVerifier for AcceptAny {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            crate::tls::provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    let config = ClientConfig::builder_with_provider(crate::tls::provider())
        .with_protocol_versions(crate::tls::VERSIONS)
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAny))
        .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(config))
}

/// Moves `sink` and `source` to a thread of their own with a current-thread
/// runtime, and runs `work` there.
fn on_thread<T: Send + 'static>(
    sink: Sink,
    source: Source,
    work: impl FnOnce(Sink, SocketReader<Source>) -> std::pin::Pin<Box<dyn Future<Output = T>>>
    + Send
    + 'static,
) -> std::thread::JoinHandle<T> {
    std::thread::spawn(move || {
        let runtime = thread_runtime();
        runtime.block_on(work(sink, SocketReader::new(source)))
    })
}

/// A frame of `len` bytes.
fn frame(len: usize) -> Outgoing {
    Outgoing::Binary(Bytes::from(vec![7; len]))
}

/// Frames go both ways, also a 64 MiB burst to a client that reads slowly,
/// while the server runtime's workers are busy; the pings sent during the
/// burst are answered and keep the connection's activity fresh.
fn frames_go_both_ways(secure: bool) {
    let runtime = server_runtime();
    let busy = Arc::new(AtomicBool::new(false));
    keep_busy(&runtime, &busy);
    let (opened, mut client) = connect(&runtime, secure);
    const CHUNK: usize = 512 * 1024;
    const CHUNKS: usize = 128;
    let (received, from_client) = mpsc::channel();
    let thread = on_thread(opened.sink, opened.source, move |mut sink, mut reader| {
        Box::pin(async move {
            let activity = reader.activity();
            let reading = tokio::spawn(async move {
                while let Ok(message) = reader.next().await {
                    if let ClientMessage::Message(data) = message {
                        let _ = received.send(data);
                    }
                }
            });
            let mut stalest = Duration::ZERO;
            let mut last_ping = Instant::now();
            activity.touch();
            for _ in 0..CHUNKS {
                if last_ping.elapsed() > Duration::from_millis(20) {
                    sink.send_frame(Outgoing::Ping).await.unwrap();
                    last_ping = Instant::now();
                }
                sink.send_frame(frame(CHUNK)).await.unwrap();
                stalest = stalest.max(activity.silent_for());
            }
            sink.send_frame(Outgoing::Binary(Bytes::from_static(b"end")))
                .await
                .unwrap();
            reading.abort();
            // The sink outlives the thread: dropping the socket while the
            // client's pongs wait unread in it would reset the connection
            // and discard the frames the client has not read yet.
            (stalest, sink)
        })
    });

    let mut payload = 0;
    let start = Instant::now();
    loop {
        match client.read(Duration::from_secs(10)).unwrap() {
            Message::Binary(data) if data.as_ref() == b"end" => break,
            Message::Binary(data) => {
                payload += data.len();
                std::thread::sleep(Duration::from_millis(2));
                if payload == CHUNK {
                    // A client message: header and text of `Message`.
                    let text = postcard::to_stdvec("hello").unwrap();
                    let mut message = postcard::to_stdvec(&crate::protocol::ClientHeader::Message(
                        text.len() as u32,
                    ))
                    .unwrap();
                    message.extend(text);
                    client.send(message);
                }
            }
            _ => {}
        }
    }
    assert_eq!(payload, CHUNK * CHUNKS);
    let (stalest, _sink) = thread.join().unwrap();
    let text = from_client.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(&text[..], &postcard::to_stdvec("hello").unwrap()[..]);
    // The burst took a while on a slow reader, and the pongs kept arriving.
    assert!(start.elapsed() > Duration::from_millis(200));
    assert!(
        stalest < Duration::from_secs(1),
        "the client was silent for {stalest:?} during the burst"
    );
    busy.store(true, Ordering::Relaxed);
}

/// The server runtime is shut down first: the send and the read pending on
/// the other thread end with an error, not a panic or a hang.
fn a_shutdown_of_the_server_runtime_ends_pending_io(secure: bool) {
    let runtime = server_runtime();
    let busy = Arc::new(AtomicBool::new(false));
    keep_busy(&runtime, &busy);
    let (opened, _client) = connect(&runtime, secure);
    let (blocked, sends_blocked) = mpsc::channel();
    let thread = on_thread(opened.sink, opened.source, move |mut sink, mut reader| {
        Box::pin(async move {
            let reading = tokio::spawn(async move { reader.next().await.is_err() });
            // The client does not read: the sends block once the socket's
            // buffers are full.
            loop {
                let sent = tokio::time::timeout(
                    Duration::from_millis(300),
                    sink.send_frame(frame(1 << 20)),
                )
                .await;
                if sent.is_err() {
                    break;
                }
            }
            blocked.send(()).unwrap();
            let start = Instant::now();
            let sent = sink.send_frame(frame(1 << 20)).await;
            let read_ended = reading.await.unwrap();
            (sent.is_err(), read_ended, start.elapsed())
        })
    });
    sends_blocked.recv_timeout(Duration::from_secs(20)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let shutdown = Instant::now();
    runtime.shutdown_timeout(Duration::from_secs(1));
    let (send_failed, read_ended, _) = thread.join().unwrap();
    assert!(send_failed, "a send after the shutdown succeeded");
    assert!(read_ended, "a read after the shutdown did not end");
    assert!(
        shutdown.elapsed() < Duration::from_secs(3),
        "the pending I/O took {:?} to end",
        shutdown.elapsed()
    );
}

/// A send cancelled in the middle of a frame, then the sink and the reader
/// dropped: the client sees the connection end at once.
fn a_drop_after_a_cancelled_send_closes_the_connection(secure: bool) {
    let runtime = server_runtime();
    let busy = Arc::new(AtomicBool::new(false));
    keep_busy(&runtime, &busy);
    let (opened, mut client) = connect(&runtime, secure);
    let thread = on_thread(opened.sink, opened.source, move |mut sink, reader| {
        Box::pin(async move {
            // The client does not read: frames go out until the socket's
            // buffers, however large the platform makes them, are full, and
            // the send that does not finish is cancelled within its frame.
            loop {
                let sent = tokio::time::timeout(
                    Duration::from_millis(300),
                    sink.send_frame(frame(1 << 20)),
                )
                .await;
                if sent.is_err() {
                    break;
                }
            }
            drop(sink);
            drop(reader);
        })
    });
    thread.join().unwrap();
    let start = Instant::now();
    // The client reads what was buffered, then the end.
    while let Some(message) = client.read(Duration::from_secs(5)) {
        if let Message::Close(_) = message {
            break;
        }
    }
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "the connection ended after {:?}",
        start.elapsed()
    );
    busy.store(true, Ordering::Relaxed);
    drop(runtime);
}

#[test]
fn frames_go_both_ways_from_another_runtime() {
    if crate::test_support::isolated() {
        return;
    }
    frames_go_both_ways(false);
}

#[test]
fn a_server_runtime_shut_down_first_ends_the_pending_io() {
    if crate::test_support::isolated() {
        return;
    }
    a_shutdown_of_the_server_runtime_ends_pending_io(false);
}

#[test]
fn a_drop_after_a_cancelled_send_ends_the_connection() {
    if crate::test_support::isolated() {
        return;
    }
    a_drop_after_a_cancelled_send_closes_the_connection(false);
}

#[cfg(feature = "tls")]
#[test]
fn frames_go_both_ways_from_another_runtime_over_tls() {
    if crate::test_support::isolated() {
        return;
    }
    frames_go_both_ways(true);
}

#[cfg(feature = "tls")]
#[test]
fn a_server_runtime_shut_down_first_ends_the_pending_io_over_tls() {
    if crate::test_support::isolated() {
        return;
    }
    a_shutdown_of_the_server_runtime_ends_pending_io(true);
}

#[cfg(feature = "tls")]
#[test]
fn a_drop_after_a_cancelled_send_ends_the_connection_over_tls() {
    if crate::test_support::isolated() {
        return;
    }
    a_drop_after_a_cancelled_send_closes_the_connection(true);
}
