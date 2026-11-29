//! The server handles of the file transfer endpoints.

use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, Location, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;

use crate::file_transfer::engine::Engine;
use crate::file_transfer::engine::{NOT_ANSWERED, OfferToken, RawOffer};
use crate::file_transfer::fs::{FileSink, Target};
use crate::file_transfer::sink::Sink;
use crate::file_transfer::source::Source;
use crate::file_transfer::{TransferError, TransferHandle, TransferMeta, meta_type_id};
use crate::protocol::file_transfer::OfferBody;
use crate::protocol::file_transfer::{AcceptMode, RejectKind};
use crate::server::Result;
use crate::server::callbacks::{CallbackHandle, CallbackResult};
use crate::server::state_server::{StateServer, WeakServer, panic_message, returned};
use crate::server_core::file_transfer as core;
use crate::server_core::file_transfer::{EVENT_FINISHED, EVENT_OFFER};
use crate::server_core::signals::SignalsManager;

/// What every endpoint handle holds.
#[derive(Clone)]
struct EndpointRef {
    id: u64,
    engine: Engine,
    server: WeakServer,
    signals: SignalsManager,
}

impl EndpointRef {
    fn new(server: &StateServer, name: String, meta_type: u32, download: bool) -> Result<Self> {
        let (id, engine, signals) = server.add_transfer(name, meta_type, download)?;
        Ok(Self {
            id,
            engine,
            server: server.downgrade(),
            signals,
        })
    }

    /// Adds a `connect` callback. The finished transfer travels with its
    /// event, so every callback of the endpoint reads the same one.
    fn connect<R: CallbackResult>(
        &self,
        location: &'static Location<'static>,
        callback: impl Fn(TransferHandle) -> R + Send + Sync + 'static,
    ) -> CallbackHandle {
        let (id, signals) = (self.id, self.signals.clone());
        self.server
            .add_raw_callback(id, location, move |payload, _| {
                if payload.first() == Some(&EVENT_FINISHED)
                    && let Some(shared) = core::finished_transfer(&signals, id)
                {
                    return returned(callback(TransferHandle::new(shared)));
                }
                Ok(())
            })
    }
}

/// An endpoint that sends files to the client.
///
/// The client side of the same state tree field receives them. `M` is the
/// type of the metadata sent with each offer, `()` for none. The endpoint
/// carries at most one unfinished transfer at a time.
pub struct Download<M = ()> {
    endpoint: EndpointRef,
    _meta: PhantomData<fn() -> M>,
}

/// An endpoint that receives files from the client.
///
/// `M` is the type of the metadata sent with each offer, `()` for none. The
/// endpoint carries at most one unfinished transfer at a time.
pub struct Upload<M = ()> {
    endpoint: EndpointRef,
    slot: Arc<ReceiverSlot<M>>,
    _meta: PhantomData<fn() -> M>,
}

type Receiver<M> = Arc<dyn Fn(TransferOffer<M>) -> Result<()> + Send + Sync>;

/// The receiver that answers the offers, if one is set.
struct Installed<M> {
    /// Tells this receiver from the one that replaced it.
    token: u64,
    location: &'static Location<'static>,
    receiver: Receiver<M>,
}

struct ReceiverSlot<M> {
    current: Mutex<Option<Installed<M>>>,
    next_token: AtomicU64,
}

/// Hands each offer to the current receiver.
struct OfferDispatch<M> {
    label: String,
    id: u64,
    engine: Engine,
    slot: Arc<ReceiverSlot<M>>,
    signals: SignalsManager,
}

impl<M: TransferMeta> OfferDispatch<M> {
    fn run(&self) {
        // The offer first, then the receiver: a worker that wakes late for an
        // older event may find a newer offer, and that one goes to the
        // receiver installed now.
        let Some(RawOffer {
            mut token,
            body,
            meta,
        }) = self.engine.take_offer(self.id)
        else {
            return;
        };
        let current = self
            .slot
            .current
            .lock()
            .as_ref()
            .map(|installed| (installed.receiver.clone(), installed.location));
        let Some((receiver, location)) = current else {
            // The receiver went away after the offer arrived.
            token.reject(RejectKind::NoReceiver, "", None);
            return;
        };
        let meta = match postcard::from_bytes::<M>(&meta) {
            Ok(meta) => meta,
            Err(error) => {
                token.fail(TransferError::Meta(error.to_string()));
                return;
            }
        };
        // An offer the receiver drops is rejected once it returns, as how
        // it returned tells.
        let deferred = token.defer_drop();
        let offer = TransferOffer::new(token, &body, meta);
        match catch_unwind(AssertUnwindSafe(|| receiver(offer))) {
            Ok(Ok(())) => deferred.finish(RejectKind::Rejected, NOT_ANSWERED),
            Ok(Err(error)) => {
                deferred.finish(RejectKind::Receiver, error.message());
                self.report(location, "failed", error.message());
            }
            Err(payload) => {
                let message = panic_message(payload.as_ref()).to_owned();
                deferred.finish(RejectKind::Receiver, &message);
                self.report(location, "panicked", &message);
            }
        }
    }

    /// Logs a failure of the receiver, in the form of other callback
    /// failures.
    #[cold]
    fn report(&self, location: &Location, what: &str, message: &str) {
        let text = format!(
            "Callback error in {}: callback at {location} {what}: {message}",
            self.label
        );
        if catch_unwind(AssertUnwindSafe(|| self.signals.error(&text))).is_err() {
            eprintln!("egui_states: {text}");
        }
    }
}

impl<M: TransferMeta> Download<M> {
    /// Registers a download endpoint under `name`.
    pub fn new(server: &StateServer, name: impl Into<String>) -> Result<Self> {
        Ok(Self {
            endpoint: EndpointRef::new(server, name.into(), meta_type_id::<M>(), true)?,
            _meta: PhantomData,
        })
    }

    /// Offers the file at `path` to the client, under its own file name or
    /// `name`.
    ///
    /// The size and modification time are read now; the file itself is read
    /// once the client accepts, and a file that changed size by then fails
    /// the transfer. `wait` and `timeout` work as in [`Self::send_bytes`].
    ///
    /// # Errors
    ///
    /// As [`Self::send_bytes`], and [`TransferError::Io`] for a file that
    /// cannot be read.
    pub fn send_file(
        &self,
        path: impl AsRef<Path>,
        name: Option<&str>,
        meta: &M,
        wait: bool,
        timeout: Option<Duration>,
    ) -> std::result::Result<TransferHandle, TransferError> {
        let (body, source) = core::file_offer(path.as_ref(), name)?;
        self.send(body, meta, source, wait, timeout)
    }

    /// Offers several files as one transfer named `name`.
    ///
    /// Each file is offered under its own file name or, with `root`, under
    /// its path relative to `root`, so the client recreates the folders.
    /// `name` follows the rules of a file name: relative, with `/` between
    /// folders, without `..` or a backslash. `wait` and `timeout` work as in
    /// [`Self::send_bytes`].
    ///
    /// # Errors
    ///
    /// As [`Self::send_file`], and [`TransferError::InvalidInput`] for no
    /// files, a file outside `root`, two files with the same name or a
    /// `name` that breaks the rules.
    pub fn send_files(
        &self,
        paths: &[PathBuf],
        name: &str,
        root: Option<&Path>,
        meta: &M,
        wait: bool,
        timeout: Option<Duration>,
    ) -> std::result::Result<TransferHandle, TransferError> {
        let (body, source) = core::files_offer(paths, name, root)?;
        self.send(body, meta, source, wait, timeout)
    }

    /// Offers `data` to the client as one file named `name`.
    ///
    /// Returns once the offer is queued; the data follows after the client
    /// accepts. Without `wait`, a send while the endpoint has an unfinished
    /// transfer fails with [`TransferError::Busy`]. With `wait`, the call
    /// blocks until the endpoint is free, up to `timeout`, and threads that
    /// wait are served in the order they called. Do not wait inside a
    /// callback: it holds a callback worker for as long as it waits.
    ///
    /// # Errors
    ///
    /// [`TransferError::NotConnected`] without a client, also when the client
    /// disconnects during the wait; [`TransferError::Busy`];
    /// [`TransferError::Timeout`]; [`TransferError::InvalidInput`] for an
    /// invalid name or a `timeout` without `wait`; [`TransferError::Meta`]
    /// for metadata that cannot be encoded or is too large.
    pub fn send_bytes(
        &self,
        data: Vec<u8>,
        name: &str,
        meta: &M,
        wait: bool,
        timeout: Option<Duration>,
    ) -> std::result::Result<TransferHandle, TransferError> {
        let (body, source) = core::bytes_offer(data, name);
        self.send(body, meta, source, wait, timeout)
    }

    pub(crate) fn send(
        &self,
        body: OfferBody,
        meta: &M,
        source: Source,
        wait: bool,
        timeout: Option<Duration>,
    ) -> std::result::Result<TransferHandle, TransferError> {
        let meta = postcard::to_stdvec(meta)
            .map(Bytes::from)
            .map_err(|error| TransferError::Meta(error.to_string()))?;
        let engine = &self.endpoint.engine;
        core::send(engine, self.endpoint.id, body, meta, source, wait, timeout)
            .map(TransferHandle::new)
    }

    /// Returns the most recent transfer of this endpoint, finished or not.
    pub fn last(&self) -> Option<TransferHandle> {
        self.endpoint
            .engine
            .last(self.endpoint.id)
            .map(TransferHandle::new)
    }

    /// Calls `callback` on a callback worker once for every transfer of this
    /// endpoint when it is done or has failed.
    ///
    /// Retain the returned handle; dropping it unregisters the callback.
    #[track_caller]
    pub fn connect<R: CallbackResult>(
        &self,
        callback: impl Fn(TransferHandle) -> R + Send + Sync + 'static,
    ) -> CallbackHandle {
        self.endpoint.connect(Location::caller(), callback)
    }
}

impl<M: TransferMeta> Upload<M> {
    /// Registers an upload endpoint under `name`.
    #[track_caller]
    pub fn new(server: &StateServer, name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        let label = format!("Upload {name}");
        let endpoint = EndpointRef::new(server, name, meta_type_id::<M>(), false)?;
        let slot = Arc::new(ReceiverSlot {
            current: Mutex::new(None),
            next_token: AtomicU64::new(1),
        });
        let dispatch = OfferDispatch {
            label,
            id: endpoint.id,
            engine: endpoint.engine.clone(),
            slot: slot.clone(),
            signals: endpoint.signals.clone(),
        };
        // The dispatcher lives as long as the server, as the endpoint stays
        // registered; it owns no `StateServer`. The receiver, which may, is
        // dropped with the handle `on_offer` returns.
        server.add_lasting_callback(endpoint.id, Location::caller(), move |payload, _| {
            if payload.first() == Some(&EVENT_OFFER) {
                dispatch.run();
            }
            Ok(())
        });
        Ok(Self {
            endpoint,
            slot,
            _meta: PhantomData,
        })
    }

    /// Returns the most recent transfer accepted on this endpoint, finished
    /// or not.
    pub fn last(&self) -> Option<TransferHandle> {
        self.endpoint
            .engine
            .last(self.endpoint.id)
            .map(TransferHandle::new)
    }

    /// Calls `callback` on a callback worker once for every accepted transfer
    /// of this endpoint when it is done or has failed.
    ///
    /// Retain the returned handle; dropping it unregisters the callback.
    #[track_caller]
    pub fn connect<R: CallbackResult>(
        &self,
        callback: impl Fn(TransferHandle) -> R + Send + Sync + 'static,
    ) -> CallbackHandle {
        self.endpoint.connect(Location::caller(), callback)
    }

    /// Sets the receiver that answers the client's offers, replacing an
    /// earlier one.
    ///
    /// The receiver runs on a callback worker with every offer the client
    /// sends. Answer the offer by accepting or rejecting it:
    /// `offer.reject(reason)` refuses it on purpose, and the client sees
    /// [`TransferError::Rejected`] with `reason`. An offer the receiver drops
    /// unanswered is rejected the same way, once it returns. The offer may
    /// also be moved elsewhere and answered later.
    ///
    /// An `Err` the receiver returns is logged on the server, as is a panic;
    /// the client sees either as [`TransferError::Receiver`] with its
    /// message, unless the offer was answered or moved elsewhere first.
    ///
    /// Retain the returned handle: dropping it removes the receiver, if it
    /// is still the current one. While no receiver is set, the client's
    /// upload fails with [`TransferError::NoReceiver`].
    #[track_caller]
    pub fn on_offer<R: CallbackResult>(
        &self,
        receiver: impl Fn(TransferOffer<M>) -> R + Send + Sync + 'static,
    ) -> CallbackHandle {
        let slot = self.slot.clone();
        let engine = self.endpoint.engine.clone();
        let id = self.endpoint.id;
        let token = slot.next_token.fetch_add(1, Ordering::Relaxed);
        let installed = Installed {
            token,
            location: Location::caller(),
            receiver: Arc::new(move |offer| receiver(offer).into_result()),
        };
        // The engine's flag changes under the lock of the slot, so it always
        // follows the last change of the receiver. The replaced receiver is
        // dropped after the lock is released, as its drop may run any code.
        let replaced = {
            let mut current = slot.current.lock();
            let replaced = current.replace(installed);
            engine.set_receiver(id, true);
            replaced
        };
        drop(replaced);
        CallbackHandle::detached(id).on_disconnect(move || {
            let removed = {
                let mut current = slot.current.lock();
                if current
                    .as_ref()
                    .is_some_and(|installed| installed.token == token)
                {
                    engine.set_receiver(id, false);
                    current.take()
                } else {
                    None
                }
            };
            drop(removed);
        })
    }

    #[cfg(any(all(test, feature = "client"), feature = "bench"))]
    pub(crate) fn discard_offers(&self) {
        self.endpoint.engine.discard_offers(self.endpoint.id);
    }
}

/// A transfer the client offers, not answered yet.
///
/// Dropping it rejects the offer.
pub struct TransferOffer<M> {
    token: OfferToken,
    name: String,
    files: Vec<OfferedFile>,
    total: u64,
    meta: M,
    body: OfferBody,
}

/// One file of an offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferedFile {
    name: String,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

impl OfferedFile {
    /// Returns the name the client gave the file: a relative path with `/`
    /// between folders. The library has checked that it stays inside a
    /// folder it is saved to.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the size in bytes; the client cannot send more.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Returns the time the file was last modified on the client, if known.
    pub fn modified(&self) -> Option<std::time::SystemTime> {
        self.modified
    }
}

impl<M> TransferOffer<M> {
    fn new(token: OfferToken, body: &OfferBody, meta: M) -> Self {
        let files: Vec<OfferedFile> = body
            .files
            .iter()
            .map(|file| OfferedFile {
                name: file.name.clone(),
                size: file.size,
                modified: file
                    .modified
                    .and_then(crate::file_transfer::fs::time_from_millis),
            })
            .collect();
        let total = files.iter().map(|file| file.size).sum();
        Self {
            token,
            name: body.name.clone(),
            files,
            total,
            meta,
            body: body.clone(),
        }
    }

    /// Returns the file name, or the name of the set for several files.
    ///
    /// The library has checked it like the name of a file: it is a relative
    /// path with `/` between folders and without `..`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the files of the offer; there is at least one.
    pub fn files(&self) -> &[OfferedFile] {
        &self.files
    }

    /// Returns the size of all files together; the client cannot send more.
    pub fn total_size(&self) -> Option<u64> {
        Some(self.total)
    }

    /// Returns the metadata the client sent with the offer.
    pub fn meta(&self) -> &M {
        &self.meta
    }

    /// Accepts a single-file offer into the file at `path`.
    ///
    /// The data goes to a temporary file next to `path`, which replaces any
    /// existing file only once the transfer is complete; missing folders are
    /// created and the client's modification time is kept.
    ///
    /// # Errors
    ///
    /// [`TransferError::Unsupported`] for an offer of several files; the
    /// offer is then rejected.
    pub fn accept_file(
        self,
        path: impl Into<PathBuf>,
    ) -> std::result::Result<TransferHandle, TransferError> {
        self.accept_into(Target::File(path.into()))
    }

    /// Accepts the offer into the folder `dir`, every file under its own
    /// name; names like `run42/0001.tiff` create subfolders.
    ///
    /// No file is saved outside of `dir`, whatever happens to the folders
    /// inside it while the transfer runs. A symbolic link or junction among
    /// those folders fails the transfer: one that is there when the first
    /// data arrives, before any file is written; one put there later, at the
    /// file it is in the way of. If the transfer fails later, files already
    /// complete stay. On Windows `dir` cannot be renamed or removed while
    /// the transfer runs.
    pub fn accept_dir(
        self,
        dir: impl Into<PathBuf>,
    ) -> std::result::Result<TransferHandle, TransferError> {
        self.accept_into(Target::Dir(dir.into()))
    }

    /// Accepts a single-file offer into memory, up to `limit` bytes; take the
    /// data with [`TransferHandle::take_data`] once it is done.
    ///
    /// # Errors
    ///
    /// [`TransferError::Unsupported`] for an offer of several files and
    /// [`TransferError::TooLarge`] for one larger than `limit`; the offer is
    /// then rejected.
    pub fn accept_memory(self, limit: u64) -> std::result::Result<TransferHandle, TransferError> {
        self.accept_sink(Sink::memory(limit), None)
    }

    /// Rejects the offer; the client's transfer fails with `reason`.
    pub fn reject(self, reason: impl Into<String>) {
        self.token
            .reject(RejectKind::Rejected, &reason.into(), None);
    }

    fn accept_into(self, target: Target) -> std::result::Result<TransferHandle, TransferError> {
        let single = matches!(target, Target::File(_));
        let path = FileSink::display_path(&target);
        let sink = Sink::Files {
            sink: Box::new(FileSink::new(target, &self.body.files)),
            single,
        };
        self.accept_sink(sink, Some(path))
    }

    fn accept_sink(
        self,
        sink: Sink,
        path: Option<PathBuf>,
    ) -> std::result::Result<TransferHandle, TransferError> {
        self.token
            .try_accept(sink, AcceptMode::Lane, path)
            .map(TransferHandle::new)
    }
}

impl<M> Clone for Download<M> {
    fn clone(&self) -> Self {
        Self {
            endpoint: self.endpoint.clone(),
            _meta: PhantomData,
        }
    }
}

impl<M> Clone for Upload<M> {
    fn clone(&self) -> Self {
        Self {
            endpoint: self.endpoint.clone(),
            slot: self.slot.clone(),
            _meta: PhantomData,
        }
    }
}

#[cfg(all(test, feature = "client"))]
mod tests;
