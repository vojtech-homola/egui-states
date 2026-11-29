//! The client handles of the file transfer endpoints.

use std::marker::PhantomData;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;

use crate::file_transfer::engine::{Engine, OfferToken, Reserve};
use crate::file_transfer::shared::TransferShared;
use crate::file_transfer::sink::Sink;
use crate::file_transfer::source::Source;
use crate::file_transfer::view::{self, EndpointView};
use crate::file_transfer::{
    TransferError, TransferHandle, TransferMeta, TransferProgress, TransferStatus,
};
use crate::protocol::file_transfer::{AcceptMode, FileEntry, OfferBody, RejectKind};

/// An endpoint that receives files from the server.
///
/// The server sends a file, a set of files or a buffer as an offer. Take the
/// offer with [`Self::take_offer`] in `update` and decide where the data goes;
/// nothing is sent until the offer is accepted. `M` is the type of the
/// metadata that comes with each offer, `()` for none. The endpoint carries at
/// most one unfinished transfer at a time.
pub struct Download<M = ()> {
    pub(crate) endpoint: u64,
    pub(crate) engine: Engine,
    _meta: PhantomData<fn() -> M>,
}

/// An endpoint that sends files to the server.
///
/// The endpoint itself is the transfer: a send returns at once, and
/// [`Self::status`], [`Self::progress`] and [`Self::name`] then show how it
/// goes. One send runs at a time; a send while one is pending or running
/// returns `false` and changes nothing. An accepted send drops what the
/// previous one left. [`Self::cancel`] stops a send and [`Self::clear`]
/// forgets a finished one; both return to [`TransferStatus::Idle`].
///
/// ```no_run
/// # fn ui(ui: &mut egui::Ui, upload: &egui_states::Upload) {
/// if ui.add_enabled(!upload.is_busy(), egui::Button::new("Upload")).clicked() {
///     upload.send_bytes(vec![0; 1024], "data.bin", ());
/// }
/// match upload.status() {
///     egui_states::TransferStatus::Running => {
///         ui.add(egui::ProgressBar::new(upload.progress().fraction().unwrap_or(0.0)));
///         if ui.button("cancel").clicked() {
///             upload.cancel();
///         }
///     }
///     egui_states::TransferStatus::Failed(error) => {
///         ui.label(error.to_string());
///     }
///     _ => {}
/// }
/// # }
/// ```
///
/// Reading the status is one atomic load, and any change of it requests a
/// repaint. The server decides where the data goes. `M` is the type of the
/// metadata that comes with each offer, `()` for none. Clones show the same
/// endpoint.
pub struct Upload<M = ()> {
    pub(crate) endpoint: u64,
    pub(crate) engine: Engine,
    view: Arc<EndpointView>,
    _meta: PhantomData<fn() -> M>,
}

/// A file on the user's machine to upload: a path on native clients, a
/// browser `File` on the web.
#[derive(Clone, Debug)]
pub struct LocalFile(LocalFileInner);

#[derive(Clone, Debug)]
enum LocalFileInner {
    #[cfg(not(target_arch = "wasm32"))]
    Path(std::path::PathBuf),
    #[cfg(target_arch = "wasm32")]
    Web(crate::file_transfer::web::WebFile),
}

#[cfg(target_arch = "wasm32")]
impl From<web_sys::File> for LocalFile {
    fn from(file: web_sys::File) -> Self {
        Self(LocalFileInner::Web(crate::file_transfer::web::WebFile(
            file,
        )))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<std::path::PathBuf> for LocalFile {
    fn from(path: std::path::PathBuf) -> Self {
        Self(LocalFileInner::Path(path))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<&std::path::Path> for LocalFile {
    fn from(path: &std::path::Path) -> Self {
        Self(LocalFileInner::Path(path.to_path_buf()))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<&str> for LocalFile {
    fn from(path: &str) -> Self {
        Self(LocalFileInner::Path(path.into()))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<String> for LocalFile {
    fn from(path: String) -> Self {
        Self(LocalFileInner::Path(path.into()))
    }
}

/// Builds the offer of `files`, named `name` for several files. It reads the
/// files' sizes, so it runs off the UI thread.
fn local_offer(
    files: Vec<LocalFile>,
    name: Option<String>,
) -> Result<(OfferBody, Source), TransferError> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use crate::file_transfer::fs::{FilesSource, file_name, stat};
        let single = files.len() == 1;
        let mut entries = Vec::with_capacity(files.len());
        let mut sources = Vec::with_capacity(files.len());
        for file in files {
            let LocalFileInner::Path(path) = file.0;
            let (entry, size) = stat(&path, file_name(&path)?)?;
            entries.push(entry);
            sources.push((path, size));
        }
        let name = match (name, single) {
            (Some(name), _) => name,
            (None, true) => entries[0].name.clone(),
            (None, false) => {
                return Err(TransferError::InvalidInput(
                    "a set of files needs a name".to_string(),
                ));
            }
        };
        let body = OfferBody {
            name,
            files: entries,
        };
        Ok((body, Source::Files(FilesSource::new(sources))))
    }
    #[cfg(target_arch = "wasm32")]
    {
        use crate::file_transfer::web::WebSource;
        let single = files.len() == 1;
        let mut entries = Vec::with_capacity(files.len());
        let mut sources = Vec::with_capacity(files.len());
        for file in files {
            let LocalFileInner::Web(file) = file.0;
            let size = file.0.size() as u64;
            entries.push(FileEntry {
                name: file.0.name(),
                size,
                modified: Some(file.0.last_modified() as i64),
            });
            sources.push((file, size));
        }
        let name = match (name, single) {
            (Some(name), _) => name,
            (None, true) => entries[0].name.clone(),
            (None, false) => {
                return Err(TransferError::InvalidInput(
                    "a set of files needs a name".to_string(),
                ));
            }
        };
        let body = OfferBody {
            name,
            files: entries,
        };
        Ok((body, Source::Web(WebSource::new(sources))))
    }
}

/// One file of an offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferedFile {
    name: String,
    size: u64,
    modified: Option<SystemTime>,
}

impl OfferedFile {
    /// Returns the name the sender gave the file: a relative path with `/`
    /// between folders, such as `run42/0001.tiff`. The library has checked
    /// that it stays inside a folder it is saved to.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Returns the time the file was last modified on the sender, if known.
    pub fn modified(&self) -> Option<SystemTime> {
        self.modified
    }
}

/// A transfer the server offers, not answered yet.
///
/// Accept it to start the transfer, or reject it. The offer may be kept
/// across frames, for example while a dialog is open. Dropping it rejects the
/// offer.
pub struct TransferOffer<M> {
    pub(crate) token: OfferToken,
    name: String,
    files: Vec<OfferedFile>,
    total: u64,
    meta: M,
}

impl<M: TransferMeta> Download<M> {
    pub(crate) fn new(endpoint: u64, engine: Engine) -> Self {
        Self {
            endpoint,
            engine,
            _meta: PhantomData,
        }
    }

    /// Takes the offer the server sent, once; `None` while there is none.
    ///
    /// Call it in `update`: a new offer requests a repaint.
    pub fn take_offer(&self) -> Option<TransferOffer<M>> {
        let raw = self.engine.take_offer(self.endpoint)?;
        let meta = match postcard::from_bytes::<M>(&raw.meta) {
            Ok(meta) => meta,
            Err(error) => {
                raw.token.fail(TransferError::Meta(error.to_string()));
                return None;
            }
        };
        Some(TransferOffer::new(raw.token, &raw.body, meta))
    }

    /// Returns the most recent transfer accepted on this endpoint, finished
    /// or not; it stays available after the connection ends.
    pub fn last(&self) -> Option<TransferHandle> {
        self.engine.last(self.endpoint).map(TransferHandle::new)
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
                modified: file.modified.and_then(time_from_millis),
            })
            .collect();
        let total = files.iter().map(|file| file.size).sum();
        Self {
            token,
            name: body.name.clone(),
            files,
            total,
            meta,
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

    /// Returns the size of all files together.
    pub fn total_size(&self) -> Option<u64> {
        Some(self.total)
    }

    /// Returns the metadata the server sent with the offer.
    pub fn meta(&self) -> &M {
        &self.meta
    }

    /// Returns whether the server withdrew the offer or the connection ended.
    /// Accepting a cancelled offer returns a handle that has already failed.
    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Accepts a single-file offer into the file at `path`.
    ///
    /// The data goes to a temporary file next to `path`, which replaces any
    /// existing file only once the transfer is complete; a failed transfer
    /// removes it. Missing folders are created, and the modification time
    /// the server sent is kept. An offer of several files is rejected, and
    /// the handle fails. No disk access happens in this call.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn accept_file(self, path: impl Into<std::path::PathBuf>) -> TransferHandle {
        let path = path.into();
        self.accept_files(crate::file_transfer::fs::Target::File(path))
    }

    /// Accepts the offer into the folder `dir`, every file under its own
    /// name; names like `run42/0001.tiff` create subfolders.
    ///
    /// Each file is written as with [`Self::accept_file`]. No file is saved
    /// outside of `dir`, whatever happens to the folders inside it while the
    /// transfer runs. A symbolic link or junction among those folders fails
    /// the transfer: one that is there when the first data arrives, before
    /// any file is written; one put there later, at the file it is in the
    /// way of. If the transfer fails later, files already complete stay. On
    /// Windows `dir` cannot be renamed or removed while the transfer runs.
    /// No disk access happens in this call.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn accept_dir(self, dir: impl Into<std::path::PathBuf>) -> TransferHandle {
        let dir = dir.into();
        self.accept_files(crate::file_transfer::fs::Target::Dir(dir))
    }

    /// The offer as it came from the server.
    fn body(&self) -> OfferBody {
        OfferBody {
            name: self.name.clone(),
            files: self
                .files
                .iter()
                .map(|file| FileEntry {
                    name: file.name.clone(),
                    size: file.size,
                    modified: file.modified.and_then(millis_from_time),
                })
                .collect(),
        }
    }

    /// Accepts the offer as browser downloads: the browser's download
    /// manager saves every file on its own, under its name with folders
    /// replaced by `_` (`run42/0001.tiff` becomes `run42_0001.tiff`).
    ///
    /// The data comes over plain HTTP from the server's port, so its size is
    /// not limited by memory. The browser decides where files go and may ask
    /// once to allow several downloads. Progress is the server's view of the
    /// bytes it has sent. Names that collide once folders are removed fail
    /// the handle.
    #[cfg(target_arch = "wasm32")]
    pub fn accept_download(self) -> TransferHandle {
        self.accept_browser(false)
    }

    /// Accepts the offer as exactly one browser download: a single file as
    /// it is, several files as one uncompressed zip named after the set,
    /// which keeps their folders and modification times. The times are
    /// exact for tools that read the zip's extended timestamp; the classic
    /// time fields hold UTC, which other tools show as local time. See
    /// [`Self::accept_download`].
    #[cfg(target_arch = "wasm32")]
    pub fn accept_download_bundled(self) -> TransferHandle {
        self.accept_browser(true)
    }

    #[cfg(any(target_arch = "wasm32", test))]
    pub(crate) fn accept_browser(self, bundled: bool) -> TransferHandle {
        let bundled = bundled && self.files.len() > 1;
        if !bundled && let Err(error) = crate::file_transfer::names::check_flattened(&self.body()) {
            return TransferHandle::new(self.token.fail(TransferError::Unsupported(error)));
        }
        let mode = if bundled {
            AcceptMode::HttpBundled
        } else {
            AcceptMode::Http
        };
        TransferHandle::new(self.token.accept(Sink::Browser, mode, None))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn accept_files(self, target: crate::file_transfer::fs::Target) -> TransferHandle {
        use crate::file_transfer::fs::{FileSink, Target};
        let single = matches!(target, Target::File(_));
        let path = FileSink::display_path(&target);
        let body = self.body();
        let sink = FileSink::new(target, &body.files);
        let sink = Sink::Files {
            sink: Box::new(sink),
            single,
        };
        TransferHandle::new(self.token.accept(sink, AcceptMode::Lane, Some(path)))
    }

    /// Accepts the offer into a single-file path that `pick` returns, for
    /// example from a file dialog.
    ///
    /// Returns a pending handle at once and runs `pick` on its own thread, so
    /// a blocking dialog does not stop the UI. `None` rejects the offer as
    /// cancelled by the user. An offer of several files fails at once, and
    /// `pick` is not run.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn accept_file_with(
        self,
        pick: impl FnOnce(&TransferOffer<M>) -> Option<std::path::PathBuf> + Send + 'static,
    ) -> TransferHandle
    where
        M: Send + 'static,
    {
        if self.files.len() != 1 {
            let error = TransferError::Unsupported(format!(
                "the offer has {} files; accept it into a folder",
                self.files.len()
            ));
            return TransferHandle::new(self.token.fail(error));
        }
        self.pick_then(pick, |offer, path| offer.accept_file(path))
    }

    /// Accepts the offer into a folder that `pick` returns, for example from
    /// a folder dialog; see [`Self::accept_dir`] and
    /// [`Self::accept_file_with`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn accept_dir_with(
        self,
        pick: impl FnOnce(&TransferOffer<M>) -> Option<std::path::PathBuf> + Send + 'static,
    ) -> TransferHandle
    where
        M: Send + 'static,
    {
        self.pick_then(pick, |offer, dir| offer.accept_dir(dir))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn pick_then(
        self,
        pick: impl FnOnce(&TransferOffer<M>) -> Option<std::path::PathBuf> + Send + 'static,
        accept: fn(TransferOffer<M>, std::path::PathBuf) -> TransferHandle,
    ) -> TransferHandle
    where
        M: Send + 'static,
    {
        self.token.expose();
        let handle = TransferHandle::new(self.token.shared().clone());
        // A thread of its own: a dialog may stay open for minutes, and the
        // runtime's threads carry the connection. The offer is shared with
        // the thread, so that it is still here to fail when the thread does
        // not start.
        let offer = std::sync::Arc::new(parking_lot::Mutex::new(Some(self)));
        let taken = offer.clone();
        let spawned = std::thread::Builder::new()
            .name("egui_states_pick".to_string())
            .spawn(move || {
                let Some(offer) = taken.lock().take() else {
                    return;
                };
                match pick(&offer) {
                    Some(path) => {
                        accept(offer, path);
                    }
                    None => offer.token.reject(
                        RejectKind::Rejected,
                        "cancelled by user",
                        Some(TransferError::Cancelled {
                            by_peer: false,
                            reason: None,
                        }),
                    ),
                }
            });
        if let Err(error) = spawned
            && let Some(offer) = offer.lock().take()
        {
            let error = TransferError::Io(format!("cannot start a thread: {error}"));
            offer.token.fail(error);
        }
        handle
    }

    /// Accepts a single-file offer into memory, up to `limit` bytes; take the
    /// data with [`TransferHandle::take_data`] once it is done.
    ///
    /// An offer of several files, or larger than `limit`, is rejected, and
    /// the handle fails.
    pub fn accept_memory(self, limit: u64) -> TransferHandle {
        TransferHandle::new(
            self.token
                .accept(Sink::memory(limit), AcceptMode::Lane, None),
        )
    }

    /// Rejects the offer; the server's transfer fails with `reason`.
    pub fn reject(self, reason: impl Into<String>) {
        self.token
            .reject(RejectKind::Rejected, &reason.into(), None);
    }
}

#[cfg(feature = "rfd")]
impl<M: Send + 'static> TransferOffer<M> {
    /// Accepts the offer where the user chooses in a file dialog.
    ///
    /// On native clients a single file goes where the user saves it, in a
    /// save dialog that suggests its name, as with [`Self::accept_file`];
    /// several files go into the folder the user picks, as with
    /// [`Self::accept_dir`]. Returns a pending handle at once and shows the
    /// dialog from a thread of its own; closing the dialog rejects the offer
    /// as cancelled by the user. A browser shows no dialog: the download
    /// manager saves the data, several files as one zip, as with
    /// `accept_download_bundled`.
    ///
    /// Needs the `rfd` feature. On Linux the dialog comes from the XDG
    /// desktop portal, or from GTK when the application turns on rfd's
    /// `gtk3` or `gtk4` feature.
    pub fn accept_with_dialog(self) -> TransferHandle {
        self.accept_with_dialog_config(|dialog| dialog)
    }

    /// Accepts the offer like [`Self::accept_with_dialog`], in a dialog that
    /// `config` adjusts, for example with a title, a filter, a starting
    /// folder, or the parent window.
    ///
    /// `config` runs at once on the calling thread and gets a dialog that
    /// already suggests the name of a single file. A browser shows no
    /// dialog and does not run `config`.
    pub fn accept_with_dialog_config(
        self,
        config: impl FnOnce(rfd::AsyncFileDialog) -> rfd::AsyncFileDialog,
    ) -> TransferHandle {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let [file] = self.files.as_slice() {
                let name = file.name.rsplit('/').next().unwrap_or(&file.name);
                let dialog = config(rfd::AsyncFileDialog::new().set_file_name(name));
                let pick = move |_: &TransferOffer<M>| {
                    block_on(dialog.save_file()).map(|picked| picked.path().to_path_buf())
                };
                self.pick_then(pick, |offer, path| offer.accept_file(path))
            } else {
                let dialog = config(rfd::AsyncFileDialog::new());
                let pick = move |_: &TransferOffer<M>| {
                    block_on(dialog.pick_folder()).map(|picked| picked.path().to_path_buf())
                };
                self.pick_then(pick, |offer, dir| offer.accept_dir(dir))
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = config;
            self.accept_browser(true)
        }
    }
}

impl<M: TransferMeta> Upload<M> {
    pub(crate) fn new(endpoint: u64, engine: Engine, view: Arc<EndpointView>) -> Self {
        Self {
            endpoint,
            engine,
            view,
            _meta: PhantomData,
        }
    }

    /// Returns where the endpoint stands.
    ///
    /// For `Idle`, `Pending`, `Running` and `Done` this is one atomic load;
    /// `Failed` copies its error.
    pub fn status(&self) -> TransferStatus {
        self.view.status()
    }

    /// Returns how far the send the status belongs to has come; nothing in
    /// `Idle`.
    ///
    /// While the send runs, each call asks the egui client to repaint again
    /// in 100 ms, so a progress bar keeps moving without other repaint
    /// requests.
    pub fn progress(&self) -> TransferProgress {
        self.view.progress()
    }

    /// Returns the file name, or the name of the set; empty in `Idle` and
    /// while a file is still being picked.
    pub fn name(&self) -> String {
        self.view.name()
    }

    /// Returns whether a send is pending or running, so a new send would
    /// return `false`.
    pub fn is_busy(&self) -> bool {
        matches!(self.view.kind(), view::PENDING | view::RUNNING)
    }

    /// Stops the send and returns to `Idle` at once, freeing the endpoint.
    /// Does nothing in `Idle`, `Done` and `Failed`.
    ///
    /// The server sees the transfer cancelled by the client. A file that is
    /// still being picked is not offered once it is picked.
    pub fn cancel(&self) {
        if self.is_busy() {
            self.engine.cancel_endpoint(self.endpoint);
        }
    }

    /// Forgets a finished result, `Done` or `Failed`, and returns to `Idle`.
    /// Does nothing otherwise.
    pub fn clear(&self) {
        self.view.clear();
    }

    /// Offers `data` to the server as one file named `name`.
    ///
    /// Returns `false` while the endpoint is busy: then nothing is sent and
    /// nothing changes. Otherwise it returns `true`, and the status belongs
    /// to this send; a send that cannot start, for example without a
    /// connection or with an invalid name, shows as `Failed` at once.
    pub fn send_bytes(&self, data: Vec<u8>, name: impl Into<String>, meta: M) -> bool {
        let name = name.into();
        let body = OfferBody {
            name: name.clone(),
            files: vec![FileEntry {
                name,
                size: data.len() as u64,
                modified: None,
            }],
        };
        self.send(body, meta, Source::bytes(data))
    }

    /// Offers `file` to the server under its own file name.
    ///
    /// Returns at once, `false` while the endpoint is busy, as with
    /// [`Self::send_bytes`]. The file's size is read on a thread of its own
    /// and the data once the server accepts, so a missing file shows as
    /// `Failed`.
    pub fn send_file(&self, file: impl Into<LocalFile>, meta: M) -> bool {
        self.send_local(vec![file.into()], None, meta)
    }

    /// Offers several files as one transfer named `name`, each under its own
    /// file name; see [`Self::send_file`]. `name` follows the rules of a file
    /// name: relative, with `/` between folders, without `..` or a
    /// backslash; one that breaks them fails the send.
    pub fn send_files(&self, files: Vec<LocalFile>, name: impl Into<String>, meta: M) -> bool {
        self.send_local(files, Some(name.into()), meta)
    }

    /// Offers the file that `pick` returns, for example from a file dialog.
    ///
    /// Returns at once, `false` while the endpoint is busy, as with
    /// [`Self::send_bytes`]. `pick` runs on a thread of its own, so a
    /// blocking dialog does not stop the UI; the send is `Pending` and the
    /// endpoint busy meanwhile. `None` returns to `Idle` and sends nothing,
    /// and a `pick` that panics fails the send.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn send_file_with(
        &self,
        pick: impl FnOnce() -> Option<LocalFile> + Send + 'static,
        meta: M,
    ) -> bool {
        self.send_picked(move || pick().map(|file| vec![file]), None, meta)
    }

    /// Offers the files that `pick` returns as one transfer named `name`;
    /// see [`Self::send_file_with`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn send_files_with(
        &self,
        pick: impl FnOnce() -> Option<Vec<LocalFile>> + Send + 'static,
        name: impl Into<String>,
        meta: M,
    ) -> bool {
        self.send_picked(pick, Some(name.into()), meta)
    }

    /// Offers the file that the future `pick` resolves to, for example from
    /// an async file dialog; it works in the browser too.
    ///
    /// On native clients the future runs on a thread of its own. Otherwise it
    /// behaves like [`Self::send_file_with`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn send_file_with_async<F>(&self, pick: F, meta: M) -> bool
    where
        F: std::future::Future<Output = Option<LocalFile>> + Send + 'static,
    {
        self.send_picked(move || block_on(pick).map(|file| vec![file]), None, meta)
    }

    /// Offers the file that the future `pick` resolves to, for example from
    /// an async file dialog such as a browser file picker.
    ///
    /// Returns at once, `false` while the endpoint is busy, as with
    /// [`Self::send_bytes`]. The send is `Pending` and the endpoint busy
    /// while the future runs; `None` returns to `Idle` and sends nothing.
    #[cfg(target_arch = "wasm32")]
    pub fn send_file_with_async<F>(&self, pick: F, meta: M) -> bool
    where
        F: std::future::Future<Output = Option<LocalFile>> + 'static,
    {
        self.send_picked_async(async move { pick.await.map(|file| vec![file]) }, None, meta)
    }

    /// Offers the files that the future `pick` resolves to as one transfer
    /// named `name`; see [`Self::send_file_with_async`].
    #[cfg(target_arch = "wasm32")]
    pub fn send_files_with_async<F>(&self, pick: F, name: impl Into<String>, meta: M) -> bool
    where
        F: std::future::Future<Output = Option<Vec<LocalFile>>> + 'static,
    {
        self.send_picked_async(pick, Some(name.into()), meta)
    }

    #[cfg(target_arch = "wasm32")]
    fn send_picked_async(
        &self,
        pick: impl std::future::Future<Output = Option<Vec<LocalFile>>> + 'static,
        name: Option<String>,
        meta: M,
    ) -> bool {
        let (reserved, meta) = match self
            .engine
            .client_reserve(self.endpoint, encode_meta(&meta))
        {
            Reserve::Busy => return false,
            Reserve::Failed => return true,
            Reserve::Reserved(reserved, meta) => (reserved, meta),
        };
        let engine = self.engine.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match pick.await {
                None => engine.release_idle(&reserved),
                Some(files) => match local_offer(files, name) {
                    Ok((body, source)) => engine.send_reserved(&reserved, body, meta, source),
                    Err(error) => engine.release(&reserved, error),
                },
            }
        });
        true
    }

    /// Offers the files that the future `pick` resolves to as one transfer
    /// named `name`; see [`Self::send_file_with_async`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn send_files_with_async<F>(&self, pick: F, name: impl Into<String>, meta: M) -> bool
    where
        F: std::future::Future<Output = Option<Vec<LocalFile>>> + Send + 'static,
    {
        self.send_picked(move || block_on(pick), Some(name.into()), meta)
    }

    fn send_local(&self, files: Vec<LocalFile>, name: Option<String>, meta: M) -> bool {
        self.send_picked(move || Some(files), name, meta)
    }

    /// Reserves the endpoint, then picks and reads the files off the
    /// calling thread.
    fn send_picked(
        &self,
        pick: impl FnOnce() -> Option<Vec<LocalFile>> + Send + 'static,
        name: Option<String>,
        meta: M,
    ) -> bool {
        let (reserved, meta) = match self
            .engine
            .client_reserve(self.endpoint, encode_meta(&meta))
        {
            Reserve::Busy => return false,
            Reserve::Failed => return true,
            Reserve::Reserved(reserved, meta) => (reserved, meta),
        };
        let (engine, shared) = (self.engine.clone(), reserved.clone());
        let work = move || {
            // A picker that panics must not leave the endpoint busy.
            let _guard = PickGuard {
                engine: &engine,
                reserved: &shared,
            };
            match pick() {
                None => engine.release_idle(&shared),
                Some(files) => match local_offer(files, name) {
                    Ok((body, source)) => engine.send_reserved(&shared, body, meta, source),
                    Err(error) => engine.release(&shared, error),
                },
            }
        };
        spawn_work(work, &self.engine, &reserved);
        true
    }

    pub(crate) fn send(&self, body: OfferBody, meta: M, source: Source) -> bool {
        self.engine
            .client_send(self.endpoint, body, encode_meta(&meta), source)
    }
}

#[cfg(feature = "rfd")]
impl<M: TransferMeta> Upload<M> {
    /// Offers the file the user picks in a file dialog; it works in the
    /// browser too.
    ///
    /// Returns at once, `false` while the endpoint is busy, as with
    /// [`Self::send_bytes`]. The send is `Pending` and the endpoint busy
    /// while the dialog is open; closing the dialog returns to `Idle` and
    /// sends nothing. Otherwise it behaves like [`Self::send_file`].
    ///
    /// Needs the `rfd` feature. On Linux the dialog comes from the XDG
    /// desktop portal, or from GTK when the application turns on rfd's
    /// `gtk3` or `gtk4` feature.
    pub fn send_file_with_dialog(&self, meta: M) -> bool {
        self.send_file_with_dialog_config(|dialog| dialog, meta)
    }

    /// Offers the file the user picks like [`Self::send_file_with_dialog`],
    /// in a dialog that `config` adjusts, for example with a title, a
    /// filter, a starting folder, or the parent window. `config` runs at
    /// once on the calling thread.
    pub fn send_file_with_dialog_config(
        &self,
        config: impl FnOnce(rfd::AsyncFileDialog) -> rfd::AsyncFileDialog,
        meta: M,
    ) -> bool {
        let dialog = config(rfd::AsyncFileDialog::new());
        let pick = async move { dialog.pick_file().await.map(picked_file) };
        self.send_file_with_async(pick, meta)
    }

    /// Offers the files the user picks in a file dialog as one transfer
    /// named `name`; see [`Self::send_file_with_dialog`] and
    /// [`Self::send_files`].
    pub fn send_files_with_dialog(&self, name: impl Into<String>, meta: M) -> bool {
        self.send_files_with_dialog_config(|dialog| dialog, name, meta)
    }

    /// Offers the files the user picks like [`Self::send_files_with_dialog`],
    /// in a dialog that `config` adjusts; see
    /// [`Self::send_file_with_dialog_config`].
    pub fn send_files_with_dialog_config(
        &self,
        config: impl FnOnce(rfd::AsyncFileDialog) -> rfd::AsyncFileDialog,
        name: impl Into<String>,
        meta: M,
    ) -> bool {
        let dialog = config(rfd::AsyncFileDialog::new());
        let pick = async move {
            let picked = dialog.pick_files().await?;
            Some(picked.into_iter().map(picked_file).collect())
        };
        self.send_files_with_async(pick, name, meta)
    }
}

/// The file behind a handle that a file dialog returned.
#[cfg(feature = "rfd")]
fn picked_file(picked: rfd::FileHandle) -> LocalFile {
    #[cfg(not(target_arch = "wasm32"))]
    {
        LocalFile::from(picked.path())
    }
    #[cfg(target_arch = "wasm32")]
    {
        LocalFile::from(picked.inner().clone())
    }
}

/// The HTTP origin of the WebSocket URL `url`, where browser downloads come
/// from.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn download_base(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("ws", url));
    let scheme = if scheme == "wss" { "https" } else { "http" };
    let authority = rest.split('/').next().unwrap_or(rest);
    format!("{scheme}://{authority}")
}

/// Lets the browser's download manager fetch `url` and save it as `name`.
#[cfg(target_arch = "wasm32")]
pub(crate) fn start_browser_download(url: &str, name: &str) {
    use web_sys::wasm_bindgen::JsCast;
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return;
    };
    let Some(body) = document.body() else {
        return;
    };
    let Ok(anchor) = document
        .create_element("a")
        .map(|element| element.unchecked_into::<web_sys::HtmlAnchorElement>())
    else {
        return;
    };
    anchor.set_href(url);
    anchor.set_download(name);
    // A link with `download` keeps the page and its WebSocket open.
    if body.append_child(&anchor).is_ok() {
        anchor.click();
        let _ = body.remove_child(&anchor);
    }
}

/// Runs `work` on a thread of its own: a dialog may stay open for minutes,
/// and the client runtime's threads carry the connection.
#[cfg(not(target_arch = "wasm32"))]
fn spawn_work(
    work: impl FnOnce() + Send + 'static,
    engine: &Engine,
    shared: &std::sync::Arc<TransferShared>,
) {
    let spawned = std::thread::Builder::new()
        .name("egui_states_pick".to_string())
        .spawn(work);
    if let Err(error) = spawned {
        engine.release(
            shared,
            TransferError::Io(format!("cannot start a thread: {error}")),
        );
    }
}

/// Ends a reserved send when the thread that picks its files panics.
struct PickGuard<'a> {
    engine: &'a Engine,
    reserved: &'a std::sync::Arc<TransferShared>,
}

impl Drop for PickGuard<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let error = TransferError::Io("picking the files panicked".to_string());
            self.engine.release(self.reserved, error);
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn spawn_work(
    work: impl FnOnce() + 'static,
    _engine: &Engine,
    _shared: &std::sync::Arc<TransferShared>,
) {
    work();
}

/// Runs a picker future to completion on the current thread.
#[cfg(not(target_arch = "wasm32"))]
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the picker")
        .block_on(future)
}

fn encode_meta<M: TransferMeta>(meta: &M) -> Result<Bytes, TransferError> {
    postcard::to_stdvec(meta)
        .map(Bytes::from)
        .map_err(|error| TransferError::Meta(error.to_string()))
}

fn millis_from_time(time: SystemTime) -> Option<i64> {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).ok(),
        Err(before) => i64::try_from(before.duration().as_millis())
            .ok()
            .map(|ms| -ms),
    }
}

fn time_from_millis(millis: i64) -> Option<SystemTime> {
    let offset = Duration::from_millis(millis.unsigned_abs());
    if millis >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(offset)
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(offset)
    }
}

impl<M> Clone for Download<M> {
    fn clone(&self) -> Self {
        Self {
            endpoint: self.endpoint,
            engine: self.engine.clone(),
            _meta: PhantomData,
        }
    }
}

impl<M> Clone for Upload<M> {
    fn clone(&self) -> Self {
        Self {
            endpoint: self.endpoint,
            engine: self.engine.clone(),
            view: self.view.clone(),
            _meta: PhantomData,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::file_transfer::TransferFrame;

    #[test]
    fn downloads_come_from_the_websocket_origin() {
        assert_eq!(
            download_base("ws://127.0.0.1:8091/ws"),
            "http://127.0.0.1:8091"
        );
        assert_eq!(download_base("wss://example.org/ws"), "https://example.org");
        assert_eq!(download_base("ws://[::1]:9000/ws"), "http://[::1]:9000");
    }

    /// A client engine with an upload endpoint, a lane that records the
    /// frames it sends and a pump that sends its data.
    pub(super) struct Fixture {
        pub(super) engine: Engine,
        pub(super) view: Arc<EndpointView>,
        frames: std::sync::mpsc::Receiver<Vec<u8>>,
        lane: crate::file_transfer::engine::StateLane,
        data: parking_lot::Mutex<tokio::sync::mpsc::Receiver<Vec<u8>>>,
        data_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
        runtime: tokio::runtime::Runtime,
        pub(super) repaints: Arc<std::sync::atomic::AtomicUsize>,
    }

    pub(super) const UP: u64 = 7;

    impl Fixture {
        /// The fixture, not connected yet.
        pub(super) fn new() -> Self {
            use crate::file_transfer::engine::{Role, Side};
            let repaints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = repaints.clone();
            let engine = Engine::new(
                Side::Client,
                Some(Arc::new(move |_| {
                    count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                })),
            );
            let view = engine.register(UP, Role::Send, 0).unwrap();
            let (tx, frames) = std::sync::mpsc::channel();
            let tx = parking_lot::Mutex::new(tx);
            let (data_tx, data) = tokio::sync::mpsc::channel(64);
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            Self {
                engine,
                view,
                frames,
                lane: Arc::new(move |message| {
                    let _ = tx.lock().send(message);
                }),
                data: parking_lot::Mutex::new(data),
                data_tx,
                runtime,
                repaints,
            }
        }

        pub(super) fn connected() -> Self {
            let fixture = Self::new();
            fixture.connect();
            fixture
        }

        pub(super) fn connect(&self) {
            let generation = self.engine.attach(self.lane.clone());
            let (engine, data) = (self.engine.clone(), self.data_tx.clone());
            self.runtime
                .spawn(async move { engine.pump(generation, data).await });
        }

        pub(super) fn upload<M: TransferMeta>(&self) -> Upload<M> {
            Upload::new(UP, self.engine.clone(), self.view.clone())
        }

        /// The next control frame the client sent.
        pub(super) fn frame(&self) -> (TransferFrame, Bytes) {
            let data = self
                .frames
                .recv_timeout(Duration::from_secs(10))
                .expect("a frame");
            decode(&data)
        }

        /// Checks that no control frame was sent, also a little later.
        pub(super) fn no_frame(&self) {
            std::thread::sleep(Duration::from_millis(30));
            if let Ok(data) = self.frames.try_recv() {
                panic!("unexpected frame {:?}", decode(&data).0);
            }
        }

        /// The serial of the offer the client sent.
        pub(super) fn offer(&self) -> u32 {
            match self.frame().0 {
                TransferFrame::Offer { serial, .. } => serial,
                other => panic!("not an offer: {other:?}"),
            }
        }

        /// The server's answer.
        pub(super) fn server(&self, frame: TransferFrame) {
            self.engine.handle_frame(UP, frame, Bytes::new());
        }

        /// The next data chunk the pump sent, decoded.
        pub(super) fn chunk(&self) -> (TransferFrame, Bytes) {
            let mut guard = self.data.lock();
            let receiver: &mut tokio::sync::mpsc::Receiver<Vec<u8>> = &mut guard;
            let data = self.runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(10), receiver.recv())
                    .await
                    .expect("a chunk in time")
                    .expect("the data lane is open")
            });
            decode(&data)
        }

        pub(super) fn repaints(&self) -> usize {
            self.repaints.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    pub(super) fn decode(data: &[u8]) -> (TransferFrame, Bytes) {
        match postcard::take_from_bytes::<crate::protocol::ClientHeader>(data).unwrap() {
            (crate::protocol::ClientHeader::Transfer(_, frame, len), rest) => {
                assert_eq!(rest.len(), len as usize);
                (frame, Bytes::copy_from_slice(rest))
            }
            _ => panic!("not a transfer message"),
        }
    }

    pub(super) fn until(label: &str, mut check: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !check() {
            assert!(std::time::Instant::now() < deadline, "timed out: {label}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn temp_file(name: &str, len: usize) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("egui_states_upload_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, vec![1; len]).unwrap();
        path
    }

    #[test]
    fn a_send_while_busy_returns_false_and_changes_nothing() {
        let f = Fixture::connected();
        let upload = f.upload::<()>();
        assert!(upload.send_bytes(vec![1; 4], "a.bin", ()));
        f.offer();
        assert_eq!(upload.status(), TransferStatus::Pending);
        assert!(upload.is_busy());
        let repaints = f.repaints();
        assert!(!upload.send_bytes(vec![2; 8], "b.bin", ()));
        assert!(!upload.send_file(temp_file("busy.bin", 3), ()));
        assert!(!upload.send_file_with(|| None, ()));
        assert_eq!(upload.status(), TransferStatus::Pending);
        assert_eq!(upload.name(), "a.bin");
        assert_eq!(upload.progress().total, Some(4));
        assert_eq!(f.repaints(), repaints);
        f.no_frame();
    }

    #[test]
    fn a_refused_send_returns_true_and_shows_failed() {
        let f = Fixture::new();
        let upload = f.upload::<String>();
        assert!(upload.send_bytes(vec![1], "a.bin", String::new()));
        assert_eq!(
            upload.status(),
            TransferStatus::Failed(TransferError::NotConnected)
        );
        assert!(upload.send_file_with(|| None, String::new()));
        assert_eq!(
            upload.status(),
            TransferStatus::Failed(TransferError::NotConnected)
        );
        assert!(!upload.is_busy());

        f.connect();
        let failed = |upload: &Upload<String>| match upload.status() {
            TransferStatus::Failed(error) => error,
            other => panic!("{other:?}"),
        };
        let large = "x".repeat(crate::protocol::VALUE_MAX_SIZE + 1);
        assert!(upload.send_bytes(vec![1], "a.bin", large.clone()));
        assert!(matches!(failed(&upload), TransferError::Meta(_)));
        assert!(upload.send_file(temp_file("meta.bin", 1), large));
        assert!(matches!(failed(&upload), TransferError::Meta(_)));
        assert!(upload.send_bytes(vec![1], "../a.bin", String::new()));
        assert!(matches!(failed(&upload), TransferError::InvalidInput(_)));
        // A set of files with an invalid name, found off the calling thread.
        let files = vec![
            LocalFile::from(temp_file("a.bin", 1)),
            LocalFile::from(temp_file("b.bin", 1)),
        ];
        assert!(upload.send_files(files, "", String::new()));
        until("the set fails", || !upload.is_busy());
        assert!(matches!(failed(&upload), TransferError::InvalidInput(_)));
        assert!(upload.send_file("/no/such/file.bin", String::new()));
        until("the file fails", || !upload.is_busy());
        assert!(matches!(failed(&upload), TransferError::Io(_)));
        // The failed send is shown, before its file was ever read.
        assert_eq!(upload.name(), "");
        assert_eq!(upload.progress().done, 0);
        f.no_frame();
    }

    #[test]
    fn an_accepted_send_drops_the_previous_result() {
        let f = Fixture::new();
        let upload = f.upload::<()>();
        upload.send_bytes(vec![1], "a.bin", ());
        assert!(matches!(upload.status(), TransferStatus::Failed(_)));
        f.connect();
        assert!(upload.send_bytes(vec![1; 3], "b.bin", ()));
        assert_eq!(upload.status(), TransferStatus::Pending);
        assert_eq!(upload.name(), "b.bin");
        let serial = f.offer();
        f.server(TransferFrame::Reject {
            serial,
            kind: crate::protocol::file_transfer::RejectKind::Rejected,
        });
        assert_eq!(
            upload.status(),
            TransferStatus::Failed(TransferError::Rejected(String::new()))
        );
        assert!(upload.send_bytes(vec![1; 5], "c.bin", ()));
        assert_eq!(upload.status(), TransferStatus::Pending);
        assert_eq!(upload.name(), "c.bin");
        assert_eq!(upload.progress().total, Some(5));
    }

    #[test]
    fn the_status_follows_the_upload_from_pending_to_done() {
        let f = Fixture::connected();
        let upload = f.upload::<()>();
        assert_eq!(upload.status(), TransferStatus::Idle);
        assert_eq!(upload.progress(), TransferProgress::default());
        upload.send_bytes(vec![1; 10], "a.bin", ());
        let serial = f.offer();
        assert_eq!(upload.status(), TransferStatus::Pending);
        f.server(TransferFrame::Accept {
            serial,
            mode: AcceptMode::Lane,
        });
        let (chunk, data) = f.chunk();
        assert_eq!(chunk, TransferFrame::Chunk { serial, last: true });
        assert_eq!(data.len(), 10);
        assert_eq!(upload.status(), TransferStatus::Running);
        assert!(upload.is_busy());
        f.server(TransferFrame::Finished {
            serial,
            error: None,
        });
        assert_eq!(upload.status(), TransferStatus::Done);
        assert!(!upload.is_busy());
        assert_eq!(upload.progress().done, 10);
        assert_eq!(upload.progress().files_done, 1);
        assert_eq!(upload.name(), "a.bin");
        // Done stays until the next send.
        assert!(upload.send_bytes(vec![1], "b.bin", ()));
        assert_eq!(upload.status(), TransferStatus::Pending);
    }

    #[test]
    fn cancel_returns_to_idle_frees_the_endpoint_and_sends_cancel() {
        let f = Fixture::connected();
        let upload = f.upload::<()>();

        // An offer the server has not answered.
        upload.send_bytes(vec![1; 10], "a.bin", ());
        let serial = f.offer();
        upload.cancel();
        assert_eq!(upload.status(), TransferStatus::Idle);
        assert!(!upload.is_busy());
        assert_eq!(f.frame().0, TransferFrame::Cancel { serial });

        // A running transfer.
        let size = 4 * crate::file_transfer::FILE_TRANSFER_WINDOW as usize;
        upload.send_bytes(vec![1; size], "b.bin", ());
        let serial = f.offer();
        f.server(TransferFrame::Accept {
            serial,
            mode: AcceptMode::Lane,
        });
        f.chunk();
        assert_eq!(upload.status(), TransferStatus::Running);
        upload.cancel();
        assert_eq!(upload.status(), TransferStatus::Idle);
        assert_eq!(upload.progress(), TransferProgress::default());
        assert_eq!(f.frame().0, TransferFrame::Cancel { serial });

        // A file still being picked.
        let (open, picked) = std::sync::mpsc::channel::<()>();
        let path = temp_file("late.bin", 2);
        assert!(upload.send_file_with(
            move || {
                let _ = picked.recv();
                Some(LocalFile::from(path))
            },
            (),
        ));
        assert_eq!(upload.status(), TransferStatus::Pending);
        upload.cancel();
        assert_eq!(upload.status(), TransferStatus::Idle);
        assert!(!upload.is_busy());
        // The endpoint takes the next send at once; the late file is not
        // offered.
        assert!(upload.send_bytes(vec![1], "c.bin", ()));
        open.send(()).unwrap();
        let serial = f.offer();
        f.no_frame();
        upload.cancel();
        assert_eq!(f.frame().0, TransferFrame::Cancel { serial });

        // Nothing to cancel.
        upload.cancel();
        f.no_frame();
        assert_eq!(upload.status(), TransferStatus::Idle);
    }

    #[test]
    fn a_closed_picker_returns_to_idle_and_sends_nothing() {
        let f = Fixture::connected();
        let upload = f.upload::<()>();
        upload.send_bytes(vec![1], "a.bin", ());
        f.offer();
        upload.cancel();
        f.frame();
        upload.send_bytes(vec![1], "b.bin", ());
        f.offer();
        // Pending a result, the picker returns nothing.
        upload.cancel();
        f.frame();
        assert!(upload.send_file_with(|| None, ()));
        until("the picker returns", || !upload.is_busy());
        assert_eq!(upload.status(), TransferStatus::Idle);
        f.no_frame();
    }

    #[test]
    fn a_panicking_picker_fails_the_send_and_frees_the_endpoint() {
        let f = Fixture::connected();
        let upload = f.upload::<()>();
        assert!(upload.send_file_with(|| panic!("the picker fails, as the test expects"), ()));
        until("the picker ends", || !upload.is_busy());
        let status = upload.status();
        assert!(
            matches!(status, TransferStatus::Failed(TransferError::Io(_))),
            "{status:?}"
        );
        // The endpoint takes the next send.
        assert!(upload.send_file_with(|| None, ()));
        until("the next picker ends", || !upload.is_busy());
        assert_eq!(upload.status(), TransferStatus::Idle);
    }

    #[test]
    fn clear_forgets_a_finished_result_and_does_nothing_otherwise() {
        let f = Fixture::new();
        let upload = f.upload::<()>();
        upload.clear();
        assert_eq!(upload.status(), TransferStatus::Idle);
        upload.send_bytes(vec![1], "a.bin", ());
        upload.clone().clear();
        assert_eq!(upload.status(), TransferStatus::Idle);

        f.connect();
        upload.send_bytes(vec![1; 3], "b.bin", ());
        let serial = f.offer();
        upload.clear();
        assert_eq!(upload.status(), TransferStatus::Pending);
        f.server(TransferFrame::Accept {
            serial,
            mode: AcceptMode::Lane,
        });
        f.chunk();
        upload.clear();
        assert_eq!(upload.status(), TransferStatus::Running);
        f.server(TransferFrame::Finished {
            serial,
            error: None,
        });
        assert_eq!(upload.status(), TransferStatus::Done);
        upload.clear();
        assert_eq!(upload.status(), TransferStatus::Idle);
        assert_eq!(upload.name(), "");
        assert_eq!(upload.progress(), TransferProgress::default());
        f.no_frame();
    }

    #[test]
    fn every_status_change_requests_a_repaint() {
        let f = Fixture::new();
        let upload = f.upload::<()>();
        let changed = |before: usize| assert!(f.repaints() > before, "no repaint");
        let before = f.repaints();
        upload.send_bytes(vec![1], "a.bin", ());
        changed(before);
        let before = f.repaints();
        upload.clear();
        changed(before);

        f.connect();
        let before = f.repaints();
        upload.send_bytes(vec![1; 3], "b.bin", ());
        changed(before);
        let serial = f.offer();
        let before = f.repaints();
        f.server(TransferFrame::Accept {
            serial,
            mode: AcceptMode::Lane,
        });
        f.chunk();
        changed(before);
        let before = f.repaints();
        f.server(TransferFrame::Finished {
            serial,
            error: None,
        });
        changed(before);
        let before = f.repaints();
        upload.clear();
        changed(before);

        let before = f.repaints();
        upload.send_bytes(vec![1; 3], "c.bin", ());
        f.offer();
        upload.cancel();
        assert!(f.repaints() >= before + 2, "a send and a cancel repaint");
    }
}
