//! A Rust client and server in one process, transferring over a real socket.

use std::net::Ipv4Addr;
use std::thread;
use std::time::{Duration, Instant};

use crate::server::{StateServer, TransferError, TransferStatus};
use crate::{Client, ClientBuilder, ConnectionState, State, StatesCreator};

struct ClientStates {
    files: crate::Download,
    inputs: crate::Upload<u32>,
}

impl State for ClientStates {
    const NAME: &'static str = "ClientStates";

    fn new(c: &mut impl StatesCreator) -> Self {
        Self {
            files: c.download("files"),
            inputs: c.upload("inputs"),
        }
    }
}

struct Peers {
    server: StateServer,
    files: super::Download,
    inputs: super::Upload<u32>,
    states: ClientStates,
    client: Client,
    port: u16,
}

fn wait<T>(label: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out: {label}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// Waits until the client's upload endpoint is free and returns how its
/// send ended.
fn uploaded(upload: &crate::Upload<u32>) -> TransferStatus {
    wait("upload end", || {
        (!upload.is_busy()).then(|| upload.status())
    })
}

/// Waits for an offer on the client's download endpoint and reads it.
fn offered<M: crate::TransferMeta, R>(
    download: &crate::Download<M>,
    f: impl FnOnce(&crate::DownloadOffer<M>) -> R,
) -> R {
    wait("offer", || {
        (download.status() == TransferStatus::Offered).then_some(())
    });
    download.read_offer(f).expect("the offer waits")
}

/// Waits until the client's download endpoint is no longer busy and returns
/// how its transfer ended.
fn downloaded<M: crate::TransferMeta>(download: &crate::Download<M>) -> TransferStatus {
    wait("download end", || {
        (!download.is_busy()).then(|| download.status())
    })
}

fn finished(handle: &super::TransferHandle) -> TransferStatus {
    wait("transfer end", || {
        handle.is_finished().then(|| handle.status())
    })
}

impl Peers {
    fn connect() -> Self {
        Self::connect_with(crate::server::ServerOptions::new(), |builder| builder)
    }

    /// Connects a client configured by `client` to a server with `options`.
    fn connect_with(
        options: crate::server::ServerOptions,
        client: impl FnOnce(ClientBuilder<ClientStates>) -> ClientBuilder<ClientStates>,
    ) -> Self {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let server = StateServer::with_options(options).unwrap();
        let files = super::Download::new(&server, "root.files").unwrap();
        let inputs = super::Upload::new(&server, "root.inputs").unwrap();
        server.finalize().unwrap();
        server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();

        let (states, client) = client(ClientBuilder::<ClientStates>::new(
            egui::Context::default(),
            port,
        ))
        .build();
        client.connect();
        wait("connection", || {
            (server.is_connected() && client.get_state() == ConnectionState::Connected)
                .then_some(())
        });
        Self {
            server,
            files,
            inputs,
            states,
            client,
            port,
        }
    }

    fn reconnect(&self) {
        self.client.disconnect();
        wait("disconnect", || (!self.server.is_connected()).then_some(()));
        wait("client state", || {
            (self.client.get_state() != ConnectionState::Connected).then_some(())
        });
        self.client.connect();
        wait("reconnection", || {
            (self.server.is_connected() && self.client.get_state() == ConnectionState::Connected)
                .then_some(())
        });
    }
}

impl Drop for Peers {
    fn drop(&mut self) {
        self.client.disconnect();
        self.server.stop();
    }
}

fn data(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 7 % 253) as u8).collect()
}

#[test]
fn bytes_travel_both_ways() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();

    let payload = data(3 * 1024 * 1024 + 17);
    let sent = peers
        .files
        .send_bytes(payload.clone(), "a.bin", &(), false, None)
        .unwrap();
    let files = &peers.states.files;
    let (name, total) = offered(files, |offer| {
        (offer.name().to_string(), offer.total_size())
    });
    assert_eq!(name, "a.bin");
    assert_eq!(total, Some(payload.len() as u64));
    assert!(files.accept_memory(u64::MAX));
    sent.wait(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(downloaded(files), TransferStatus::Done);
    assert_eq!(files.take_data().unwrap(), payload);
    assert_eq!(files.progress().files_done, 1);
    // The data goes once; the status stays until it is cleared.
    assert!(files.take_data().is_none());
    assert_eq!(files.status(), TransferStatus::Done);
    files.clear();
    assert_eq!(files.status(), TransferStatus::Idle);

    // Upload: the server has no receiver yet, so the offer is rejected.
    let inputs = &peers.states.inputs;
    assert!(inputs.send_bytes(vec![1, 2, 3], "b.bin", 7));
    assert_eq!(
        uploaded(inputs),
        TransferStatus::Failed(TransferError::NoReceiver)
    );
    crate::bench_support_test::discard(&peers.inputs);
    assert!(inputs.send_bytes(data(500_000), "c.bin", 9));
    assert_eq!(uploaded(inputs), TransferStatus::Done);
    assert_eq!(inputs.name(), "c.bin");
    assert_eq!(inputs.progress().done, 500_000);
}

#[test]
fn a_busy_endpoint_refuses_or_waits() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let first = peers
        .files
        .send_bytes(vec![1; 10], "a", &(), false, None)
        .unwrap();
    assert_eq!(
        peers
            .files
            .send_bytes(vec![1], "b", &(), false, None)
            .unwrap_err(),
        TransferError::Busy
    );
    assert_eq!(
        peers
            .files
            .send_bytes(vec![1], "b", &(), true, Some(Duration::from_millis(30)))
            .unwrap_err(),
        TransferError::Timeout
    );
    let files = peers.files.clone();
    let waiter = thread::spawn(move || {
        files.send_bytes(vec![2], "c", &(), true, Some(Duration::from_secs(10)))
    });
    let files = &peers.states.files;
    offered(files, |_| ());
    assert!(files.accept_memory(10));
    assert_eq!(finished(&first), TransferStatus::Done);
    let second = waiter.join().unwrap().unwrap();
    offered(files, |_| ());
    assert!(files.accept_memory(1));
    second.wait(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(downloaded(files), TransferStatus::Done);
    assert_eq!(files.take_data().unwrap(), vec![2]);

    // A client upload while busy is refused and leaves the status alone.
    crate::bench_support_test::discard(&peers.inputs);
    let inputs = &peers.states.inputs;
    assert!(inputs.send_bytes(vec![0; 10], "x", 1));
    if !inputs.send_bytes(vec![0; 10], "y", 1) {
        assert_eq!(inputs.name(), "x");
    }
    assert_eq!(uploaded(inputs), TransferStatus::Done);
}

#[test]
fn cancel_and_disconnect_fail_transfers_on_both_sides() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let size = 200 * 1024 * 1024;
    let sent = peers
        .files
        .send_bytes(vec![0; size], "big", &(), false, None)
        .unwrap();
    let files = &peers.states.files;
    offered(files, |_| ());
    assert!(files.accept_memory(u64::MAX));
    wait("progress", || (files.progress().done > 0).then_some(()));
    files.cancel();
    assert_eq!(files.status(), TransferStatus::Idle);
    assert!(matches!(
        finished(&sent),
        TransferStatus::Failed(TransferError::Cancelled { by_peer: true, .. })
    ));

    let sent = peers
        .files
        .send_bytes(vec![0; size], "big", &(), false, None)
        .unwrap();
    offered(files, |_| ());
    assert!(files.accept_memory(u64::MAX));
    wait("progress", || (files.progress().done > 0).then_some(()));
    peers.reconnect();
    assert_eq!(
        finished(&sent),
        TransferStatus::Failed(TransferError::Disconnected)
    );
    assert_eq!(
        downloaded(files),
        TransferStatus::Failed(TransferError::Disconnected)
    );

    // The next connection transfers again.
    let again = peers
        .files
        .send_bytes(vec![5; 100], "again", &(), false, None)
        .unwrap();
    offered(files, |_| ());
    assert!(files.accept_memory(100));
    again.wait(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(downloaded(files), TransferStatus::Done);
    assert_eq!(files.take_data().unwrap(), vec![5; 100]);
}

#[test]
fn sending_without_a_client_is_refused() {
    let server = StateServer::new().unwrap();
    let files = super::Download::<()>::new(&server, "root.files").unwrap();
    server.finalize().unwrap();
    assert_eq!(
        files
            .send_bytes(vec![1], "a", &(), false, None)
            .unwrap_err(),
        TransferError::NotConnected
    );
    assert_eq!(
        files
            .send_bytes(vec![1], "a", &(), false, Some(Duration::from_secs(1)))
            .unwrap_err(),
        TransferError::InvalidInput("a timeout needs wait".to_string())
    );
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "egui_states_transfer_{name}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn listing(dir: &std::path::Path) -> Vec<String> {
    fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, root, out);
            } else {
                out.push(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[test]
fn files_are_saved_with_their_names_and_times() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let source = temp_dir("source");
    let target = temp_dir("target");
    std::fs::create_dir_all(source.join("run/frames")).unwrap();
    std::fs::write(source.join("run/a.bin"), data(700_000)).unwrap();
    std::fs::write(source.join("run/frames/0001.raw"), data(5)).unwrap();
    std::fs::write(source.join("run/empty"), b"").unwrap();
    let time = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    std::fs::File::options()
        .write(true)
        .open(source.join("run/a.bin"))
        .unwrap()
        .set_modified(time)
        .unwrap();

    let reported = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = reported.clone();
    let _callback = peers.files.connect(move |handle| {
        seen.lock()
            .unwrap()
            .push((handle.name().to_string(), handle.status()));
    });

    // One file, replacing an existing one.
    std::fs::write(target.join("saved.bin"), b"old").unwrap();
    let sent = peers
        .files
        .send_file(source.join("run/a.bin"), None, &(), false, None)
        .unwrap();
    let files = &peers.states.files;
    let (name, modified) = offered(files, |offer| {
        (offer.name().to_string(), offer.files()[0].modified())
    });
    assert_eq!(name, "a.bin");
    assert_eq!(modified, Some(time), "the offer carries the time");
    assert!(files.accept_file(target.join("saved.bin")));
    sent.wait(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(downloaded(files), TransferStatus::Done);
    assert_eq!(
        std::fs::read(target.join("saved.bin")).unwrap(),
        data(700_000)
    );
    let modified = std::fs::metadata(target.join("saved.bin"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(modified, time);
    assert_eq!(listing(&target), ["saved.bin"], "no temporary file is left");

    // Several files with their folders.
    let paths = [
        source.join("run/a.bin"),
        source.join("run/frames/0001.raw"),
        source.join("run/empty"),
    ];
    let sent = peers
        .files
        .send_files(&paths, "run", Some(&source), &(), false, None)
        .unwrap();
    assert_eq!(offered(files, |offer| offer.files().len()), 3);
    assert!(files.accept_dir(target.join("copy")));
    sent.wait(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(downloaded(files), TransferStatus::Done);
    assert_eq!(
        listing(&target.join("copy")),
        ["run/a.bin", "run/empty", "run/frames/0001.raw"]
    );
    assert_eq!(files.progress().files_done, 3);
    assert_eq!(
        std::fs::read(target.join("copy/run/frames/0001.raw")).unwrap(),
        data(5)
    );

    // A folder offer cannot go into one file.
    let sent = peers
        .files
        .send_files(&paths, "run", Some(&source), &(), false, None)
        .unwrap();
    offered(files, |_| ());
    assert!(files.accept_file(target.join("x")));
    assert!(matches!(
        files.status(),
        TransferStatus::Failed(TransferError::Unsupported(_))
    ));
    assert!(matches!(
        sent.wait(Some(Duration::from_secs(10))).unwrap_err(),
        TransferError::Rejected(_)
    ));

    wait("callbacks", || {
        (reported.lock().unwrap().len() == 3).then_some(())
    });
    let reported = reported.lock().unwrap().clone();
    assert_eq!(reported[0], ("a.bin".to_string(), TransferStatus::Done));
    assert_eq!(reported[1], ("run".to_string(), TransferStatus::Done));
    assert!(matches!(
        reported[2].1,
        TransferStatus::Failed(TransferError::Rejected(_))
    ));
    let _ = std::fs::remove_dir_all(&source);
    let _ = std::fs::remove_dir_all(&target);
}

#[test]
fn pickers_run_off_the_calling_thread() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let target = temp_dir("picked");

    let sent = peers
        .files
        .send_bytes(data(1000), "a.bin", &(), false, None)
        .unwrap();
    let files = &peers.states.files;
    offered(files, |_| ());
    let (release, released) = std::sync::mpsc::channel::<()>();
    let path = target.join("picked.bin");
    assert!(files.accept_file_with(move |offer| {
        assert_eq!(offer.name(), "a.bin");
        released.recv().unwrap();
        Some(path)
    }));
    assert_eq!(files.status(), TransferStatus::Pending);
    assert_eq!(files.name(), "a.bin");
    // The offer is being answered: it cannot be read or answered again.
    assert!(files.read_offer(|_| ()).is_none());
    assert!(!files.accept_memory(10));
    release.send(()).unwrap();
    assert_eq!(downloaded(files), TransferStatus::Done);
    sent.wait(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(
        std::fs::read(target.join("picked.bin")).unwrap(),
        data(1000)
    );

    // A closed dialog rejects the offer.
    let sent = peers
        .files
        .send_bytes(data(10), "b.bin", &(), false, None)
        .unwrap();
    offered(files, |_| ());
    assert!(files.accept_dir_with(|_| None));
    assert_eq!(downloaded(files), TransferStatus::Idle);
    assert_eq!(
        sent.wait(Some(Duration::from_secs(10))).unwrap_err(),
        TransferError::Rejected("cancelled by user".to_string())
    );
    let _ = std::fs::remove_dir_all(&target);
}

#[test]
fn a_cancelled_download_leaves_no_partial_file() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let source = temp_dir("big_source");
    let target = temp_dir("big_target");
    let file = std::fs::File::create(source.join("big.bin")).unwrap();
    file.set_len(512 * 1024 * 1024).unwrap();
    drop(file);

    let sent = peers
        .files
        .send_file(source.join("big.bin"), None, &(), false, None)
        .unwrap();
    let files = &peers.states.files;
    offered(files, |_| ());
    assert!(files.accept_file(target.join("big.bin")));
    wait("progress", || (files.progress().done > 0).then_some(()));
    sent.cancel_with("enough");
    assert_eq!(
        downloaded(files),
        TransferStatus::Failed(TransferError::Cancelled {
            by_peer: true,
            reason: Some("enough".to_string())
        })
    );
    wait("cleanup", || listing(&target).is_empty().then_some(()));

    // A file that changes size after the offer fails both sides.
    std::fs::write(source.join("small.bin"), data(100)).unwrap();
    let sent = peers
        .files
        .send_file(source.join("small.bin"), None, &(), false, None)
        .unwrap();
    std::fs::write(source.join("small.bin"), data(50)).unwrap();
    offered(files, |_| ());
    assert!(files.accept_file(target.join("small.bin")));
    assert!(matches!(
        sent.wait(Some(Duration::from_secs(10))).unwrap_err(),
        TransferError::Io(_)
    ));
    assert!(matches!(
        downloaded(files),
        TransferStatus::Failed(TransferError::Io(_))
    ));
    wait("cleanup", || listing(&target).is_empty().then_some(()));

    assert!(matches!(
        peers
            .files
            .send_file(source.join("missing"), None, &(), false, None)
            .unwrap_err(),
        TransferError::Io(_)
    ));
    assert!(matches!(
        peers
            .files
            .send_files(
                &[source.join("small.bin")],
                "x",
                Some(&target),
                &(),
                false,
                None
            )
            .unwrap_err(),
        TransferError::InvalidInput(_)
    ));
    let _ = std::fs::remove_dir_all(&source);
    let _ = std::fs::remove_dir_all(&target);
}

#[test]
fn uploads_reach_the_server_receiver() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let source = temp_dir("upload_source");
    let target = temp_dir("upload_target");
    std::fs::write(source.join("a.bin"), data(300_000)).unwrap();
    std::fs::write(source.join("b.bin"), data(7)).unwrap();

    // Without a receiver, offers are rejected.
    let inputs = &peers.states.inputs;
    assert!(inputs.send_bytes(vec![1], "x", 0));
    assert_eq!(
        uploaded(inputs),
        TransferStatus::Failed(TransferError::NoReceiver)
    );

    let dir = target.clone();
    let offers = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = offers.clone();
    let receiver = peers.inputs.on_offer(move |offer| {
        seen.lock()
            .unwrap()
            .push((offer.name().to_string(), *offer.meta()));
        if offer.total_size() > Some(1_000_000) {
            offer.reject("too large");
        } else if offer.files().len() == 1 && offer.name() == "mem.bin" {
            offer.accept_memory(1024).unwrap();
        } else {
            offer.accept_dir(&dir).unwrap();
        }
    });

    assert!(inputs.send_files(
        vec![source.join("a.bin").into(), source.join("b.bin").into()],
        "set",
        5,
    ));
    assert_eq!(uploaded(inputs), TransferStatus::Done);
    assert_eq!(listing(&target), ["a.bin", "b.bin"]);
    assert_eq!(std::fs::read(target.join("a.bin")).unwrap(), data(300_000));
    let server_side = wait("server handle", || peers.inputs.last());
    assert_eq!(server_side.status(), TransferStatus::Done);
    assert_eq!(server_side.path(), Some(target.clone()));

    assert!(inputs.send_bytes(b"small".to_vec(), "mem.bin", 6));
    assert_eq!(uploaded(inputs), TransferStatus::Done);
    let server_side = wait("server handle", || {
        peers.inputs.last().filter(|h| h.name() == "mem.bin")
    });
    server_side.wait(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(server_side.take_data().unwrap(), b"small");

    assert!(inputs.send_bytes(vec![0; 2_000_000], "big.bin", 7));
    assert_eq!(
        uploaded(inputs),
        TransferStatus::Failed(TransferError::Rejected("too large".to_string()))
    );
    assert_eq!(
        *offers.lock().unwrap(),
        [
            ("set".to_string(), 5),
            ("mem.bin".to_string(), 6),
            ("big.bin".to_string(), 7)
        ]
    );

    // Client-side failures: a missing file and a closed dialog.
    assert!(inputs.send_file(source.join("missing"), 0));
    assert!(matches!(
        uploaded(inputs),
        TransferStatus::Failed(TransferError::Io(_))
    ));
    let (release, released) = std::sync::mpsc::channel::<()>();
    assert!(inputs.send_file_with(
        move || {
            released.recv().unwrap();
            None
        },
        0,
    ));
    assert!(inputs.is_busy());
    assert!(!inputs.send_bytes(vec![1], "x", 0));
    assert_eq!(inputs.status(), TransferStatus::Pending);
    release.send(()).unwrap();
    assert_eq!(uploaded(inputs), TransferStatus::Idle);

    // An async picker on its own thread.
    let path = source.join("b.bin");
    assert!(inputs.send_file_with_async(async move { Some(path.into()) }, 8));
    assert_eq!(uploaded(inputs), TransferStatus::Done);

    // Dropping the receiver rejects offers again.
    drop(receiver);
    assert!(inputs.send_bytes(vec![1], "x", 0));
    assert_eq!(
        uploaded(inputs),
        TransferStatus::Failed(TransferError::NoReceiver)
    );
    let _ = std::fs::remove_dir_all(&source);
    let _ = std::fs::remove_dir_all(&target);
}

/// A minimal browser: one HTTP request, the status, headers and body.
/// An offer the receiver cannot accept the way it asks is rejected: the
/// receiver gets the error, and the endpoint no transfer.
/// Sends a small upload and returns how it ended.
fn upload(peers: &Peers, meta: u32) -> TransferStatus {
    assert!(peers.states.inputs.send_bytes(vec![1, 2, 3], "u.bin", meta));
    uploaded(&peers.states.inputs)
}

fn accept(offer: super::TransferOffer<u32>) {
    offer.accept_memory(16).unwrap();
}

#[test]
fn an_upload_without_a_receiver_fails_with_no_receiver() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    assert_eq!(
        upload(&peers, 0),
        TransferStatus::Failed(TransferError::NoReceiver)
    );
    let receiver = peers.inputs.on_offer(accept);
    assert_eq!(upload(&peers, 0), TransferStatus::Done);
    drop(receiver);
    assert_eq!(
        upload(&peers, 0),
        TransferStatus::Failed(TransferError::NoReceiver)
    );
}

#[test]
fn a_second_on_offer_replaces_the_first() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (a, b) = (seen.clone(), seen.clone());
    let _first = peers.inputs.on_offer(move |offer| {
        a.lock().unwrap().push("first");
        accept(offer);
    });
    let _second = peers.inputs.on_offer(move |offer| {
        b.lock().unwrap().push("second");
        accept(offer);
    });
    assert_eq!(upload(&peers, 0), TransferStatus::Done);
    assert_eq!(upload(&peers, 0), TransferStatus::Done);
    assert_eq!(*seen.lock().unwrap(), ["second", "second"]);
}

#[test]
fn dropping_a_replaced_receiver_handle_keeps_the_newer_one() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let first = peers.inputs.on_offer(|offer| offer.reject("the first"));
    let second = peers.inputs.on_offer(accept);
    drop(first);
    assert_eq!(upload(&peers, 0), TransferStatus::Done);
    drop(second);
    assert_eq!(
        upload(&peers, 0),
        TransferStatus::Failed(TransferError::NoReceiver)
    );
}

#[test]
fn a_receiver_that_panics_fails_the_upload_with_receiver_and_its_message() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let _receiver = peers.inputs.on_offer(|offer| {
        if *offer.meta() == 5 {
            panic!("the receiver broke on {}", offer.meta());
        }
        accept(offer);
    });
    assert_eq!(
        upload(&peers, 5),
        TransferStatus::Failed(TransferError::Receiver(
            "the receiver broke on 5".to_string()
        ))
    );
    // The receiver stays and takes the next offer.
    assert_eq!(upload(&peers, 1), TransferStatus::Done);
}

#[test]
fn a_receiver_that_returns_err_fails_the_upload_with_receiver() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let _receiver = peers.inputs.on_offer(|offer| -> crate::server::Result<()> {
        Err(format!("no room for {}", offer.name()).into())
    });
    assert_eq!(
        upload(&peers, 0),
        TransferStatus::Failed(TransferError::Receiver("no room for u.bin".to_string()))
    );
}

#[test]
fn a_receiver_that_answers_and_then_fails_keeps_its_answer() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let _receiver = peers.inputs.on_offer(|offer| -> crate::server::Result<()> {
        match *offer.meta() {
            1 => {
                offer.accept_memory(16).unwrap();
                Err("failed after the accept".into())
            }
            2 => {
                offer.accept_memory(16).unwrap();
                panic!("panicked after the accept, as the test expects");
            }
            3 => {
                offer.reject("refused first");
                Err("failed after the rejection".into())
            }
            _ => {
                offer.reject("refused first");
                panic!("panicked after the rejection, as the test expects");
            }
        }
    });
    assert_eq!(upload(&peers, 1), TransferStatus::Done);
    assert_eq!(upload(&peers, 2), TransferStatus::Done);
    let refused = TransferStatus::Failed(TransferError::Rejected("refused first".to_string()));
    assert_eq!(upload(&peers, 3), refused);
    assert_eq!(upload(&peers, 4), refused);
}

#[test]
fn a_long_receiver_failure_reaches_the_client_cut() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let _receiver = peers
        .inputs
        .on_offer(|_| -> crate::server::Result<()> { Err("é".repeat(10_000).into()) });
    let status = upload(&peers, 0);
    let TransferStatus::Failed(TransferError::Receiver(message)) = status else {
        panic!("{status:?}");
    };
    assert!(
        message.len() <= crate::protocol::MAX_FAILURE_MESSAGE,
        "{}",
        message.len()
    );
    assert!(message.starts_with("éé"), "{message}");
    assert!(message.ends_with('…'), "{message}");
}

#[test]
fn an_unanswered_offer_is_rejected_as_not_answered() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let _receiver = peers.inputs.on_offer(|offer| {
        let _ = offer.name();
    });
    assert_eq!(
        upload(&peers, 0),
        TransferStatus::Failed(TransferError::Rejected(
            "the offer was not answered".to_string()
        ))
    );
}

#[test]
fn an_offer_moved_out_of_the_receiver_can_be_answered_later() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let parked = std::sync::Arc::new(std::sync::Mutex::new(None));
    let slot = parked.clone();
    // The receiver fails after it moved the offer out: the offer is left
    // alone.
    let _receiver = peers
        .inputs
        .on_offer(move |offer| -> crate::server::Result<()> {
            *slot.lock().unwrap() = Some(offer);
            Err("parked".into())
        });
    let inputs = &peers.states.inputs;
    assert!(inputs.send_bytes(vec![1, 2, 3], "u.bin", 0));
    let offer = wait("parked offer", || parked.lock().unwrap().take());
    thread::sleep(Duration::from_millis(50));
    assert_eq!(inputs.status(), TransferStatus::Pending);
    accept(offer);
    assert_eq!(uploaded(inputs), TransferStatus::Done);
}

#[test]
fn a_client_cancel_reaches_the_server_as_cancelled_by_peer() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let _receiver = peers.inputs.on_offer(|offer| {
        offer.accept_memory(u64::MAX).unwrap();
    });
    let ended = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = ended.clone();
    let _callback = peers.inputs.connect(move |handle| {
        seen.lock().unwrap().push(handle.status());
    });
    let inputs = &peers.states.inputs;
    let endless = crate::protocol::file_transfer::OfferBody {
        name: "endless.bin".to_string(),
        files: vec![crate::protocol::file_transfer::FileEntry {
            name: "endless.bin".to_string(),
            size: 1 << 40,
            modified: None,
        }],
    };
    let source = crate::file_transfer::source::Source::Pattern { remaining: 1 << 40 };
    assert!(inputs.send(endless, 0, source));
    wait("running", || (inputs.progress().done > 0).then_some(()));
    assert_eq!(inputs.status(), TransferStatus::Running);
    inputs.cancel();
    assert_eq!(inputs.status(), TransferStatus::Idle);
    assert!(!inputs.is_busy());
    let ended = wait("server side", || ended.lock().unwrap().first().cloned());
    assert_eq!(
        ended,
        TransferStatus::Failed(TransferError::Cancelled {
            by_peer: true,
            reason: None
        })
    );
    // The endpoint takes the next send at once.
    assert!(inputs.send_bytes(vec![1; 3], "next.bin", 0));
    assert_eq!(uploaded(inputs), TransferStatus::Done);
}

#[test]
fn a_refused_accept_is_not_a_transfer_of_the_endpoint() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = errors.clone();
    let _receiver = peers.inputs.on_offer(move |offer| {
        seen.lock().unwrap().push(offer.accept_memory(4).err());
    });
    let ended = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = ended.clone();
    let _callback = peers.inputs.connect(move |handle| {
        seen.lock().unwrap().push(handle.status());
    });

    let inputs = &peers.states.inputs;
    assert!(inputs.send_bytes(data(5), "big.bin", 0));
    assert_eq!(
        uploaded(inputs),
        TransferStatus::Failed(TransferError::Rejected(TransferError::TooLarge.to_string()))
    );
    assert_eq!(*errors.lock().unwrap(), [Some(TransferError::TooLarge)]);
    assert!(peers.inputs.last().is_none());

    // The callbacks run in order: the one of the refused offer would be
    // first.
    assert!(inputs.send_bytes(data(4), "small.bin", 0));
    assert_eq!(uploaded(inputs), TransferStatus::Done);
    wait("callback", || {
        (!ended.lock().unwrap().is_empty()).then_some(())
    });
    assert_eq!(*ended.lock().unwrap(), [TransferStatus::Done]);
    assert_eq!(
        *errors.lock().unwrap(),
        [Some(TransferError::TooLarge), None]
    );
}

fn http(port: u16, method: &str, path: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    parse_response(&response)
}

/// Splits an HTTP response into its status, headers, and body.
fn parse_response(response: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let split = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(response[..split].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .map(|line| {
            let (name, value) = line.split_once(": ").unwrap();
            (name.to_ascii_lowercase(), value.to_string())
        })
        .collect();
    (status, headers, response[split + 4..].to_vec())
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> &'a str {
    headers
        .iter()
        .find(|(header, _)| header == name)
        .map(|(_, value)| value.as_str())
        .unwrap_or("")
}

/// Collects the downloads the client would hand to the browser.
fn browser(
    peers: &Peers,
) -> std::sync::mpsc::Receiver<crate::file_transfer::engine::BrowserDownload> {
    let (sender, downloads) = std::sync::mpsc::channel();
    let sender = std::sync::Mutex::new(sender);
    peers
        .states
        .files
        .engine
        .set_ticket_hook(std::sync::Arc::new(move |download| {
            let _ = sender.lock().unwrap().send(download);
        }));
    downloads
}

fn path(download: &crate::file_transfer::engine::BrowserDownload) -> String {
    format!(
        "{}{}",
        crate::file_transfer::engine::DOWNLOAD_PATH,
        download.ticket
    )
}

#[cfg(feature = "tls")]
#[test]
fn browser_downloads_stream_over_tls() {
    if crate::test_support::isolated() {
        return;
    }
    let mut options = crate::server::ServerOptions::new();
    options.tls = true;
    let peers = Peers::connect_with(options, |client| client.tls(crate::Tls::AcceptAny));
    let downloads = browser(&peers);

    let payload = data(3_000_000);
    let sent = peers
        .files
        .send_bytes(payload.clone(), "a.bin", &(), false, None)
        .unwrap();
    offered(&peers.states.files, |_| ());
    assert!(peers.states.files.accept_browser(false));
    let download = downloads.recv_timeout(Duration::from_secs(10)).unwrap();
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        path(&download)
    );
    let (status, headers, body) =
        parse_response(&crate::test_support::https(peers.port, request.as_bytes()));
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-length"),
        payload.len().to_string()
    );
    assert!(body == payload, "the body differs from the payload");
    sent.wait(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(downloaded(&peers.states.files), TransferStatus::Done);
}

#[test]
fn browser_downloads_stream_over_http() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let downloads = browser(&peers);
    let next = || downloads.recv_timeout(Duration::from_secs(10)).unwrap();

    // A site mounted above the reserved prefix must not intercept tickets.
    let site = temp_dir("web");
    std::fs::write(site.join("index.html"), "page").unwrap();
    peers
        .server
        .start_web_at("/egui-states/", Some(&site))
        .unwrap();
    std::fs::remove_dir_all(site).unwrap();
    assert_eq!(http(peers.port, "GET", "/egui-states/").2, b"page");

    // One file.
    let payload = data(1_500_000);
    let sent = peers
        .files
        .send_bytes(payload.clone(), "ünï a.bin", &(), false, None)
        .unwrap();
    offered(&peers.states.files, |_| ());
    assert!(peers.states.files.accept_browser(false));
    let download = next();
    assert_eq!(download.name, "ünï a.bin");
    // A HEAD does not use the ticket up.
    assert_eq!(http(peers.port, "HEAD", &path(&download)).0, 405);
    let (status, headers, body) = http(peers.port, "GET", &path(&download));
    assert_eq!(status, 200);
    assert_eq!(body, payload);
    assert_eq!(
        header(&headers, "content-length"),
        payload.len().to_string()
    );
    assert!(
        header(&headers, "content-disposition").contains("filename*=UTF-8''%C3%BCn%C3%AF%20a.bin")
    );
    sent.wait(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(downloaded(&peers.states.files), TransferStatus::Done);
    assert_eq!(peers.states.files.progress().done, payload.len() as u64);
    // A ticket works once, and unknown paths are not found.
    assert_eq!(http(peers.port, "GET", &path(&download)).0, 404);
    assert_eq!(http(peers.port, "GET", "/other").0, 404);

    // Several files, one download each, folders flattened.
    let source = temp_dir("browser_source");
    std::fs::create_dir_all(source.join("run")).unwrap();
    std::fs::write(source.join("run/a.txt"), b"alpha").unwrap();
    std::fs::write(source.join("run/b.txt"), b"beta").unwrap();
    let paths = [source.join("run/a.txt"), source.join("run/b.txt")];
    let sent = peers
        .files
        .send_files(&paths, "run", Some(&source), &(), false, None)
        .unwrap();
    offered(&peers.states.files, |_| ());
    assert!(peers.states.files.accept_browser(false));
    let first = next();
    assert_eq!(first.name, "run_a.txt");
    assert_eq!(http(peers.port, "GET", &path(&first)).2, b"alpha");
    let second = next();
    assert_eq!(second.name, "run_b.txt");
    assert_eq!(http(peers.port, "GET", &path(&second)).2, b"beta");
    sent.wait(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(downloaded(&peers.states.files), TransferStatus::Done);
    assert_eq!(peers.states.files.progress().files_done, 2);

    // Several files as one zip.
    let sent = peers
        .files
        .send_files(&paths, "run", Some(&source), &(), false, None)
        .unwrap();
    offered(&peers.states.files, |_| ());
    assert!(peers.states.files.accept_browser(true));
    let bundle = next();
    assert_eq!(bundle.name, "run.zip");
    let (status, headers, body) = http(peers.port, "GET", &path(&bundle));
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "content-type"), "application/zip");
    assert_eq!(header(&headers, "content-length"), body.len().to_string());
    assert_eq!(&body[..2], b"PK");
    sent.wait(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(downloaded(&peers.states.files), TransferStatus::Done);
    let zip = source.join("bundle.zip");
    std::fs::write(&zip, &body).unwrap();
    let script = "import sys, zipfile\nz = zipfile.ZipFile(sys.argv[1])\nassert z.testzip() is None\nprint(sorted((i.filename, z.read(i).decode()) for i in z.infolist()))\n";
    if let Ok(output) = std::process::Command::new("python3")
        .args(["-c", script])
        .arg(&zip)
        .output()
    {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            "[('run/a.txt', 'alpha'), ('run/b.txt', 'beta')]"
        );
    }
    let _ = std::fs::remove_dir_all(&source);
}

#[test]
fn a_browser_that_stops_cancels_the_download() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    stopped_browser_cancels_the_download(&peers, |port| {
        std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap()
    });
}

/// Over TLS the end of a download can wait in the TLS layer for a browser
/// that reads slowly, so a download is only finished once that is sent too.
#[cfg(feature = "tls")]
#[test]
fn a_browser_that_stops_cancels_the_download_over_tls() {
    if crate::test_support::isolated() {
        return;
    }
    let mut options = crate::server::ServerOptions::new();
    options.tls = true;
    let peers = Peers::connect_with(options, |client| client.tls(crate::Tls::AcceptAny));
    stopped_browser_cancels_the_download(&peers, crate::test_support::tls_connect);
}

/// Starts a browser download on a connection from `connect`, reads its
/// beginning and drops the connection.
fn stopped_browser_cancels_the_download<S: std::io::Read + std::io::Write>(
    peers: &Peers,
    connect: impl FnOnce(u16) -> S,
) {
    let downloads = browser(peers);
    let sent = peers
        .files
        .send_bytes(vec![0; 64 * 1024 * 1024], "big.bin", &(), false, None)
        .unwrap();
    offered(&peers.states.files, |_| ());
    assert!(peers.states.files.accept_browser(false));
    let download = downloads.recv_timeout(Duration::from_secs(10)).unwrap();
    {
        let mut stream = connect(peers.port);
        write!(
            stream,
            "GET {} HTTP/1.1\r\nHost: x\r\n\r\n",
            path(&download)
        )
        .unwrap();
        let mut start = [0u8; 4096];
        stream.read_exact(&mut start).unwrap();
        // The browser closes the connection, as a cancel in its download list does.
    }
    let reason = Some("the browser stopped the download".to_string());
    assert_eq!(
        finished(&sent),
        TransferStatus::Failed(TransferError::Cancelled {
            by_peer: true,
            reason: reason.clone()
        })
    );
    assert_eq!(
        downloaded(&peers.states.files),
        TransferStatus::Failed(TransferError::Cancelled {
            by_peer: true,
            reason
        })
    );
}

/// A download streams for as long as the browser takes. It must not hold one
/// of the places for connections that are new, or enough slow downloads
/// would keep everyone else out.
#[test]
fn a_streaming_download_leaves_room_for_new_connections() {
    use std::io::{Read, Write};
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let downloads = browser(&peers);
    let sent = peers
        .files
        .send_bytes(vec![0; 64 * 1024 * 1024], "big.bin", &(), false, None)
        .unwrap();
    offered(&peers.states.files, |_| ());
    assert!(peers.states.files.accept_browser(false));
    let download = downloads.recv_timeout(Duration::from_secs(10)).unwrap();
    let connect = || std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, peers.port)).unwrap();

    // A browser that took the start of the download and reads no further.
    let mut slow = connect();
    write!(slow, "GET {} HTTP/1.1\r\nHost: x\r\n\r\n", path(&download)).unwrap();
    let mut start = [0u8; 4096];
    slow.read_exact(&mut start).unwrap();

    // Idle peers take every place for a new connection but one.
    let idle: Vec<_> = (0..crate::server_core::MAX_PENDING_CONNECTIONS - 1)
        .map(|_| connect())
        .collect();
    let mut request = connect();
    request
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(request, "GET /other HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut answer = [0u8; 12];
    request
        .read_exact(&mut answer)
        .expect("the download held the last place");
    assert_eq!(&answer, b"HTTP/1.1 404");

    drop(idle);
    drop(slow);
    assert!(matches!(finished(&sent), TransferStatus::Failed(_)));
}

/// Waits until only `holders` still hold the transfer: the callback workers
/// let go of a finished transfer once its event is delivered.
fn released(handle: &super::TransferHandle, holders: usize) {
    wait("release", || {
        (std::sync::Arc::strong_count(&handle.shared) == holders).then_some(())
    });
}

#[test]
fn connect_callbacks_all_run_and_release_the_transfer() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let names = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (first, second) = (names.clone(), names.clone());
    let a = peers.files.connect(move |transfer| {
        first.lock().unwrap().push(transfer.name().to_string());
    });
    let b = peers.files.connect(move |transfer| {
        second.lock().unwrap().push(transfer.name().to_string());
    });
    let sent = peers
        .files
        .send_bytes(vec![1; 10], "a", &(), false, None)
        .unwrap();
    offered(&peers.states.files, |_| ());
    assert!(peers.states.files.accept_memory(10));
    sent.wait(Some(Duration::from_secs(10))).unwrap();
    wait("callbacks", || {
        (names.lock().unwrap().len() == 2).then_some(())
    });
    assert_eq!(*names.lock().unwrap(), ["a", "a"]);
    // This handle and the endpoint's last one.
    released(&sent, 2);

    // Without callbacks, finished transfers are not kept at all.
    drop((a, b));
    let sent = peers
        .files
        .send_bytes(vec![1; 10], "b", &(), false, None)
        .unwrap();
    offered(&peers.states.files, |_| ());
    assert!(peers.states.files.accept_memory(10));
    sent.wait(Some(Duration::from_secs(10))).unwrap();
    released(&sent, 2);
    assert_eq!(names.lock().unwrap().len(), 2);
}

/// A receiver of offers gets the endpoint's finished events too and ignores
/// them; the transfers, with the data taken into memory, must still be let
/// go.
#[test]
fn a_receiver_without_connect_callbacks_keeps_no_finished_transfers() {
    if crate::test_support::isolated() {
        return;
    }
    let peers = Peers::connect();
    let accepted = std::sync::Arc::new(std::sync::Mutex::new(None));
    let slot = accepted.clone();
    let _receiver = peers.inputs.on_offer(move |offer| {
        *slot.lock().unwrap() = offer.accept_memory(1024).ok();
    });
    assert!(peers.states.inputs.send_bytes(vec![7; 100], "mem.bin", 1));
    assert_eq!(uploaded(&peers.states.inputs), TransferStatus::Done);
    let received = wait("accept", || accepted.lock().unwrap().take());
    assert_eq!(finished(&received), TransferStatus::Done);
    // This handle and the endpoint's last one.
    released(&received, 2);
    assert_eq!(received.take_data().unwrap(), vec![7; 100]);
}

#[test]
fn a_connect_callback_can_send_at_once() {
    if crate::test_support::isolated() {
        return;
    }
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let server = StateServer::new().unwrap();
    let files = super::Download::<()>::new(&server, "root.files").unwrap();
    let _inputs = super::Upload::<u32>::new(&server, "root.inputs").unwrap();
    server.finalize().unwrap();
    let (sender, results) = std::sync::mpsc::channel();
    let sender = std::sync::Mutex::new(sender);
    let _callback = server.on_connect(move |_| {
        let sent = files.send_bytes(vec![1], "hello", &(), false, None);
        let _ = sender.lock().unwrap().send(sent.map(|_| ()));
    });
    server.start(port, Some(Ipv4Addr::LOCALHOST), None).unwrap();
    let (_states, client) =
        ClientBuilder::<ClientStates>::new(egui::Context::default(), port).build();
    client.connect();
    assert_eq!(
        results.recv_timeout(Duration::from_secs(10)).unwrap(),
        Ok(())
    );
    client.disconnect();
    server.stop();
}
