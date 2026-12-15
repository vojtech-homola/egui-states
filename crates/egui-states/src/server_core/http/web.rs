//! Optional static websites served on the same port as the WebSocket.
//!
//! While any site is served, every new connection's HTTP request head is read
//! ahead into its [`Stream`] until it is complete. The bytes stay queued in the
//! stream, so a WebSocket upgrade is handed on with its request still unread.
//! Other requests are answered from an in-memory snapshot of the page
//! directory.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::mounts::{self, Routes};
use crate::server_core::net::stream::Stream;

// Large enough for browser requests carrying cookies of other localhost apps.
pub(super) const MAX_REQUEST_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_DIRECTORY_DEPTH: usize = 32;
// A built WASM client takes a few MB, so this only stops a mistaken path such
// as a repository root from being read into memory.
pub(super) const DEFAULT_MAX_SIZE: u64 = 128 * 1024 * 1024;
pub(super) const LINGER_TIMEOUT: Duration = Duration::from_secs(1);
// A slow link still makes progress; a peer that accepts nothing for this long
// has stalled and would otherwise hold its socket and page snapshot forever.
const WRITE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
// Windows accepts a whole non-blocking send while its send buffer has room, so
// one unbounded write would hide a stalled peer from the idle timeout.
const MAX_WRITE_CHUNK: usize = 256 * 1024;

struct WebFile {
    body: Bytes,
    content_type: &'static str,
    etag: String,
}

/// Why a page directory could not be loaded.
#[derive(Debug)]
pub(crate) enum LoadError {
    /// Reading the file system failed. The error keeps the original kind and
    /// its message names the path.
    Io(io::Error),
    /// A start without an explicit or remembered directory.
    MissingPath(String),
    /// The directory was read but cannot be served as a page.
    Invalid(String),
}

impl LoadError {
    /// Returns a mapper that adds `path` to an I/O error message.
    fn reading(path: &Path) -> impl FnOnce(io::Error) -> Self + '_ {
        move |e| {
            Self::Io(io::Error::new(
                e.kind(),
                format!("reading {} failed: {e}", path.display()),
            ))
        }
    }
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::MissingPath(mount) if mount == "/" => {
                f.write_str("no root directory configured. Set web_path or supply a path when starting the site")
            }
            Self::MissingPath(mount) => {
                write!(f, "no directory configured for mount {mount:?}. Supply a path when starting the site")
            }
            Self::Invalid(message) => f.write_str(message),
        }
    }
}

/// In-memory snapshot of a static web page directory.
pub(crate) struct WebSite {
    files: HashMap<String, WebFile>,
}

impl WebSite {
    /// Loads every file below `root`, which must contain `index.html`.
    pub(super) fn load(root: &Path, max_size: u64) -> Result<Self, LoadError> {
        if !std::fs::metadata(root)
            .map_err(LoadError::reading(root))?
            .is_dir()
        {
            return Err(LoadError::Invalid(format!(
                "web page path {} is not a directory",
                root.display()
            )));
        }

        let files = load_files(root, max_size)?;
        if !files.contains_key("index.html") {
            return Err(LoadError::Invalid(format!(
                "web page directory {} does not contain index.html",
                root.display()
            )));
        }

        Ok(Self { files })
    }

    fn get(&self, path: &str) -> Option<&WebFile> {
        self.files.get(path)
    }
}

/// Reads the files of a page directory into memory.
///
/// Files and directories whose names start with `.` (`.git`, `.env`) are not
/// part of a page and are skipped. Symlinks are followed, except to a
/// directory that is already being read, which would otherwise repeat
/// itself. Fails once the files exceed `max_size` bytes.
fn load_files(root: &Path, max_size: u64) -> Result<HashMap<String, WebFile>, LoadError> {
    let mut loader = Loader {
        files: HashMap::new(),
        ancestors: Vec::new(),
        size: 0,
        max_size,
    };
    loader.directory(root, "", 0)?;
    Ok(loader.files)
}

struct Loader {
    files: HashMap<String, WebFile>,
    /// Resolved paths of the directories being read, outermost first.
    ancestors: Vec<PathBuf>,
    size: u64,
    max_size: u64,
}

impl Loader {
    fn directory(&mut self, directory: &Path, prefix: &str, depth: usize) -> Result<(), LoadError> {
        if depth > MAX_DIRECTORY_DEPTH {
            return Err(LoadError::Invalid(format!(
                "web page directory {} is nested too deeply",
                directory.display()
            )));
        }

        // A link to this directory or one of its parents would be read again
        // inside itself; skip it instead.
        let resolved = std::fs::canonicalize(directory).map_err(LoadError::reading(directory))?;
        if self.ancestors.contains(&resolved) {
            return Ok(());
        }
        self.ancestors.push(resolved);
        let result = self.entries(directory, prefix, depth);
        self.ancestors.pop();
        result
    }

    fn entries(&mut self, directory: &Path, prefix: &str, depth: usize) -> Result<(), LoadError> {
        let entries = std::fs::read_dir(directory).map_err(LoadError::reading(directory))?;
        for entry in entries {
            let entry = entry.map_err(LoadError::reading(directory))?;
            let path = entry.path();
            // Names that are not UTF-8 cannot be addressed by a request path.
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let key = format!("{prefix}{name}");
            // Follows symlinks, so linked files and directories are served too.
            let metadata = std::fs::metadata(&path).map_err(LoadError::reading(&path))?;

            if metadata.is_dir() {
                self.directory(&path, &format!("{key}/"), depth + 1)?;
            } else if metadata.is_file() {
                // Check before reading so an oversized file is never loaded.
                self.check_size(metadata.len())?;
                let body = self
                    .read_file(&path, metadata.len())
                    .map_err(LoadError::reading(&path))?;
                // The file may have grown since its metadata was read. The read
                // stops one byte past the limit, so this rejects such a file
                // without loading all of it.
                self.check_size(body.len() as u64)?;
                self.size += body.len() as u64;
                // Different mounts can serve the same URL with identical
                // timestamps and sizes. Include the source path without
                // hashing large WASM binaries or sending the path itself.
                let mut source = DefaultHasher::new();
                path.hash(&mut source);
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |time| time.as_nanos());
                let etag = format!("\"{:x}-{modified:x}-{:x}\"", source.finish(), body.len());
                self.files.insert(
                    key,
                    WebFile {
                        content_type: content_type(&name),
                        body: Bytes::from(body),
                        etag,
                    },
                );
            }
        }
        Ok(())
    }

    /// Reads `path`, stopping one byte past the remaining size budget.
    ///
    /// `expected` is the size reported by its metadata, used to allocate once.
    fn read_file(&self, path: &Path, expected: u64) -> io::Result<Vec<u8>> {
        let limit = self.max_size.saturating_sub(self.size).saturating_add(1);
        let file = std::fs::File::open(path)?;
        let mut body = Vec::new();
        // An explicitly raised limit can exceed the platform's address space.
        let capacity = usize::try_from(expected.min(limit))
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        body.try_reserve_exact(capacity)
            .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
        io::Read::read_to_end(&mut io::Read::take(file, limit), &mut body)?;
        Ok(body)
    }

    /// Fails if adding `size` bytes would exceed the page size limit.
    fn check_size(&self, size: u64) -> Result<(), LoadError> {
        if size > self.max_size.saturating_sub(self.size) {
            let limit = if self.max_size.is_multiple_of(1024 * 1024) {
                format!("{} MiB", self.max_size >> 20)
            } else {
                format!("{} bytes", self.max_size)
            };
            return Err(LoadError::Invalid(format!(
                "web page files exceed the {limit} limit"
            )));
        }
        Ok(())
    }
}

fn content_type(name: &str) -> &'static str {
    let extension = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    match extension.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => "application/octet-stream",
    }
}

struct RequestHead {
    length: usize,
    method: String,
    path: String,
    if_none_match: Option<String>,
    /// Where a plain request to a TLS server is redirected to.
    #[cfg(feature = "tls")]
    host: Option<String>,
}

enum Parsed {
    /// More of the head is needed.
    Partial,
    WebSocket,
    Http(RequestHead),
    Invalid,
    /// The request head exceeds [`MAX_REQUEST_HEAD`] or [`MAX_HEADERS`].
    TooLarge,
}

/// Outcome of inspecting a new connection while the web page is served.
pub(crate) enum Dispatch {
    /// A WebSocket upgrade request; its head is still unread.
    WebSocket(Stream),
    /// A plain HTTP request; answer it with [`serve`].
    Http(Stream, HttpRequest),
    /// The peer closed the connection without sending anything.
    Closed,
}

/// Parsed request head, or the error status to answer with.
pub(crate) struct HttpRequest(Result<RequestHead, u16>);

impl HttpRequest {
    /// The request path, as sent.
    pub(crate) fn path(&self) -> Option<&str> {
        self.0.as_ref().ok().map(|head| head.path.as_str())
    }

    /// The request method.
    pub(super) fn method(&self) -> Option<&str> {
        self.0.as_ref().ok().map(|head| head.method.as_str())
    }

    /// The bytes of the request head, still queued in the stream.
    pub(super) fn head_len(&self) -> Option<usize> {
        self.0.as_ref().ok().map(|head| head.length)
    }

    /// The status a request that could not be parsed is answered with.
    pub(super) fn error_status(&self) -> Option<u16> {
        self.0.as_ref().err().copied()
    }
}

/// Reads the request head ahead to tell WebSocket upgrades from HTTP requests.
///
/// The caller bounds this with a timeout; a peer that never completes its
/// request head would otherwise keep the connection open.
pub(crate) async fn dispatch(mut stream: Stream) -> io::Result<Dispatch> {
    loop {
        let parsed = parse_head(stream.ahead());
        return Ok(match parsed {
            Parsed::Partial if stream.ahead().len() >= MAX_REQUEST_HEAD => {
                Dispatch::Http(stream, HttpRequest(Err(431)))
            }
            Parsed::Partial => match stream.read_ahead(MAX_REQUEST_HEAD).await {
                Ok(0) => Dispatch::Closed,
                Ok(_) => continue,
                Err(error) if gone(&error) => Dispatch::Closed,
                Err(error) => return Err(error),
            },
            Parsed::WebSocket => Dispatch::WebSocket(stream),
            Parsed::Http(head) => Dispatch::Http(stream, HttpRequest(Ok(head))),
            Parsed::Invalid => Dispatch::Http(stream, HttpRequest(Err(400))),
            Parsed::TooLarge => Dispatch::Http(stream, HttpRequest(Err(431))),
        });
    }
}

/// Whether `error` only says that the peer went away.
///
/// A peer that goes away before its request head is complete sent no request,
/// as when a client drops a connection it opened in advance and never used.
/// Over TLS that is common and often abrupt: the client has not read the
/// session tickets the server sent after the handshake, so the system resets
/// the connection, or the client closes it without the TLS closing message.
fn gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
    )
}

fn parse_head(buffer: &[u8]) -> Parsed {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut headers);
    match request.parse(buffer) {
        Ok(httparse::Status::Complete(length)) => {
            let header = |name: &str| {
                request
                    .headers
                    .iter()
                    .find(|h| h.name.eq_ignore_ascii_case(name))
                    .and_then(|h| std::str::from_utf8(h.value).ok())
            };
            let upgrade = header("Upgrade").is_some_and(|value| {
                value
                    .split(',')
                    .any(|p| p.trim().eq_ignore_ascii_case("websocket"))
            });
            if upgrade {
                return Parsed::WebSocket;
            }
            Parsed::Http(RequestHead {
                length,
                method: request.method.unwrap_or_default().to_owned(),
                path: request.path.unwrap_or_default().to_owned(),
                if_none_match: header("If-None-Match").map(str::to_owned),
                #[cfg(feature = "tls")]
                host: header("Host").map(str::to_owned),
            })
        }
        Ok(httparse::Status::Partial) => Parsed::Partial,
        Err(httparse::Error::TooManyHeaders) => Parsed::TooLarge,
        Err(_) => Parsed::Invalid,
    }
}

/// Answers one HTTP request from the selected mount and closes the connection.
pub(crate) async fn serve(
    stream: Stream,
    request: HttpRequest,
    routes: Arc<Routes>,
) -> io::Result<()> {
    serve_with_idle_timeout(stream, request, routes, WRITE_IDLE_TIMEOUT).await
}

async fn serve_with_idle_timeout(
    mut stream: Stream,
    request: HttpRequest,
    routes: Arc<Routes>,
    idle_timeout: Duration,
) -> io::Result<()> {
    let mut buffer = vec![0; MAX_REQUEST_HEAD];
    let response = match request.0 {
        Ok(head) => {
            // Consume the head read ahead; it is already queued, so this does not wait.
            stream.read_exact(&mut buffer[..head.length]).await?;
            respond(&head, &routes)
        }
        Err(status) => Response::error(status),
    };

    let mut header = format!(
        "HTTP/1.1 {}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n",
        status_line(response.status),
    );
    // A 304 omits the length rather than misstate that of the cached file.
    if let Some(length) = response.content_length {
        let _ = write!(header, "Content-Length: {length}\r\n");
    }
    if let Some(file) = response.file {
        let _ = write!(
            header,
            "Content-Type: {}\r\nCache-Control: no-cache\r\nETag: {}\r\n",
            file.content_type, file.etag
        );
    } else {
        // A mount change can immediately invalidate a redirect or a miss.
        header.push_str("Content-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\n");
    }
    if let Some(location) = response.location {
        let _ = write!(header, "Location: {location}\r\n");
    }
    if response.status == 405 {
        header.push_str("Allow: GET, HEAD\r\n");
    }
    header.push_str("\r\n");

    // Keep only the selected file's shared bytes during a slow write.
    let body = response.body;
    drop(routes);
    send_and_close(stream, &header, body.as_deref(), idle_timeout).await
}

/// Sends a response and closes the connection once the peer has read it.
async fn send_and_close(
    mut stream: Stream,
    head: &str,
    body: Option<&[u8]>,
    idle_timeout: Duration,
) -> io::Result<()> {
    write_all_with_idle_timeout(&mut stream, head.as_bytes(), idle_timeout).await?;
    if let Some(body) = body {
        write_all_with_idle_timeout(&mut stream, body, idle_timeout).await?;
    }
    // Over TLS, this also sends what is still buffered, so it can stall too.
    tokio::time::timeout(idle_timeout, stream.shutdown())
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;

    // Closing a socket with unread input makes the kernel send a reset, which
    // can discard the response before the browser reads it. Drain whatever the
    // peer still sends until it closes its side.
    let mut buffer = vec![0; 16 * 1024];
    let _ = tokio::time::timeout(LINGER_TIMEOUT, async {
        while stream.read(&mut buffer).await.is_ok_and(|size| size > 0) {}
    })
    .await;
    Ok(())
}

/// What a plain connection to a server that speaks TLS is answered with.
#[cfg(feature = "tls")]
pub(crate) enum Refused {
    /// A browser page request, redirected to `https://`.
    Redirected,
    /// A WebSocket or another request that cannot be redirected.
    RequiresTls,
    /// Nothing; the peer closed the connection.
    Closed,
}

/// Answers a plain connection to a server that speaks TLS.
///
/// A browser that opens the `http://` address of a page is sent to its
/// `https://` address. The redirect is temporary, so browsers do not keep
/// using it once the server runs without TLS. Everything else, such as a
/// native client without TLS, is told that the server requires TLS.
///
/// The caller bounds this with a timeout.
#[cfg(feature = "tls")]
pub(crate) async fn refuse_plain(stream: Stream) -> io::Result<Refused> {
    const BODY: &[u8] = b"This server requires TLS (https:// or wss://).\n";
    let (stream, location, status) = match dispatch(stream).await? {
        Dispatch::Closed => return Ok(Refused::Closed),
        Dispatch::WebSocket(stream) => (stream, None, 426),
        Dispatch::Http(stream, HttpRequest(Err(status))) => (stream, None, status),
        Dispatch::Http(stream, HttpRequest(Ok(head))) => {
            let location = redirect_location(&head);
            let status = if location.is_some() { 307 } else { 426 };
            (stream, location.map(|l| (l, head.method == "HEAD")), status)
        }
    };
    let mut header = format!(
        "HTTP/1.1 {}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nContent-Type: text/plain; charset=utf-8\r\n",
        status_line(status)
    );
    let refused = match &location {
        Some((location, _)) => {
            let _ = write!(header, "Location: {location}\r\n");
            Refused::Redirected
        }
        None => {
            if status == 426 {
                header.push_str("Upgrade: TLS/1.3, HTTP/1.1\r\n");
            }
            Refused::RequiresTls
        }
    };
    let body = if status == 426 {
        BODY
    } else {
        status_line(status).as_bytes()
    };
    let _ = write!(header, "Content-Length: {}\r\n\r\n", body.len());
    let send_body = !matches!(location, Some((_, true)));
    send_and_close(
        stream,
        &header,
        send_body.then_some(body),
        WRITE_IDLE_TIMEOUT,
    )
    .await?;
    Ok(refused)
}

/// The `https://` address of a plain `GET` or `HEAD` request, when its `Host`
/// is a valid address.
///
/// TLS is served on the port the request came to. A `Host` without a port
/// means the browser used port 80, the default of `http://`, which the
/// address must then name, or the browser would go to port 443.
#[cfg(feature = "tls")]
fn redirect_location(head: &RequestHead) -> Option<String> {
    if !matches!(head.method.as_str(), "GET" | "HEAD") || !head.path.starts_with('/') {
        return None;
    }
    let host = head.host.as_deref()?;
    let (_, port) = crate::server_core::http::origin::split_authority(host)?;
    let port = if port.is_none() { ":80" } else { "" };
    Some(format!("https://{host}{port}{}", head.path))
}

/// Writes all of `data`, failing once the peer accepts nothing for `idle_timeout`.
async fn write_all_with_idle_timeout(
    stream: &mut Stream,
    mut data: &[u8],
    idle_timeout: Duration,
) -> io::Result<()> {
    while !data.is_empty() {
        let chunk = &data[..data.len().min(MAX_WRITE_CHUNK)];
        let written = tokio::time::timeout(idle_timeout, stream.write(chunk))
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        data = &data[written..];
    }
    Ok(())
}

struct Response<'a> {
    status: u16,
    content_length: Option<usize>,
    file: Option<&'a WebFile>,
    body: Option<Bytes>,
    location: Option<String>,
}

impl Response<'static> {
    fn error(status: u16) -> Self {
        let body = status_line(status).as_bytes();
        Self {
            status,
            content_length: Some(body.len()),
            file: None,
            body: Some(Bytes::from_static(body)),
            location: None,
        }
    }
}

fn respond<'a>(head: &RequestHead, routes: &'a Routes) -> Response<'a> {
    let is_head = match head.method.as_str() {
        "GET" => false,
        "HEAD" => true,
        _ => return Response::error(405),
    };
    let file = match resolve_path(&head.path, routes) {
        Some(Target::File(file)) => file,
        Some(Target::Redirect(location)) => {
            return Response {
                status: 307,
                content_length: Some(0),
                file: None,
                body: None,
                location: Some(location),
            };
        }
        None => {
            let mut response = Response::error(404);
            if is_head {
                // HEAD responses carry no body; the length still describes a GET.
                response.body = None;
            }
            return response;
        }
    };

    if head
        .if_none_match
        .as_deref()
        .is_some_and(|tags| tags.split(',').any(|t| t.trim() == file.etag))
    {
        return Response {
            status: 304,
            content_length: None,
            file: Some(file),
            body: None,
            location: None,
        };
    }

    Response {
        status: 200,
        content_length: Some(file.body.len()),
        file: Some(file),
        body: (!is_head).then(|| file.body.clone()),
        location: None,
    }
}

enum Target<'a> {
    File(&'a WebFile),
    Redirect(String),
}

/// Decode once, before selecting a mount. Only the longest matching prefix
/// owns this URL, even if its file table has no entry for the requested key.
fn resolve_path<'a>(target: &str, routes: &'a Routes) -> Option<Target<'a>> {
    let target = target.split('#').next()?;
    let raw = target.split('?').next()?;
    if !raw.starts_with('/') {
        return None;
    }
    let mut path = percent_decode(raw)?;
    if mounts::reserved(&path)
        || path.contains(['\\', '\0'])
        || path.contains("//")
        || path.split('/').any(|s| matches!(s, "." | ".."))
    {
        return None;
    }
    for (prefix, site) in routes {
        let Some(rest) = path.strip_prefix(prefix) else {
            continue;
        };
        if rest.is_empty() {
            // Use the original escaped URL so decoded bytes never reach a header.
            return Some(Target::Redirect(format!("{raw}/{}", &target[raw.len()..])));
        }
        if rest.starts_with('/') {
            if path.ends_with('/') {
                path.push_str("index.html");
            }
            return site.get(&path[prefix.len() + 1..]).map(Target::File);
        }
    }
    None
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            // Only literal slashes delimit segments in the browser's URL.
            if byte == b'/' {
                return None;
            }
            output.push(byte);
            index += 3;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(output).ok()
}

fn status_line(status: u16) -> &'static str {
    match status {
        200 => "200 OK",
        304 => "304 Not Modified",
        307 => "307 Temporary Redirect",
        400 => "400 Bad Request",
        404 => "404 Not Found",
        405 => "405 Method Not Allowed",
        426 => "426 Upgrade Required",
        431 => "431 Request Header Fields Too Large",
        _ => "500 Internal Server Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory(files: &[(&str, &str)]) -> tempdir::TempDir {
        let dir = tempdir::TempDir::new();
        for (name, content) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        dir
    }

    fn site(files: &[(&str, &str)]) -> (tempdir::TempDir, Routes) {
        let dir = directory(files);
        let site = WebSite::load(dir.path(), DEFAULT_MAX_SIZE).unwrap();
        (dir, vec![(String::new(), Arc::new(site))])
    }

    // Minimal self-cleaning temporary directory; the crate has no dev-dependencies.
    mod tempdir {
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicUsize, Ordering};

        pub(super) struct TempDir(PathBuf);

        impl TempDir {
            pub(super) fn new() -> Self {
                static COUNTER: AtomicUsize = AtomicUsize::new(0);
                let path = std::env::temp_dir().join(format!(
                    "egui-states-web-{}-{}",
                    std::process::id(),
                    COUNTER.fetch_add(1, Ordering::Relaxed)
                ));
                std::fs::create_dir_all(&path).unwrap();
                Self(path)
            }

            pub(super) fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    fn head(method: &str, path: &str) -> RequestHead {
        RequestHead {
            length: 0,
            method: method.into(),
            path: path.into(),
            if_none_match: None,
            #[cfg(feature = "tls")]
            host: None,
        }
    }

    #[test]
    fn load_requires_index_and_collects_nested_files() {
        let dir = tempdir::TempDir::new();
        std::fs::write(dir.path().join("app.js"), "js").unwrap();
        let error = WebSite::load(dir.path(), DEFAULT_MAX_SIZE).err().unwrap();
        assert!(
            matches!(&error, LoadError::Invalid(m) if m.contains("index.html")),
            "{error}"
        );

        let file = dir.path().join("app.js");
        let error = WebSite::load(&file, DEFAULT_MAX_SIZE).err().unwrap();
        assert!(
            matches!(&error, LoadError::Invalid(m) if m.contains("not a directory")),
            "{error}"
        );

        // File system failures keep their kind and name the path.
        let missing = dir.path().join("missing");
        let error = WebSite::load(&missing, DEFAULT_MAX_SIZE).err().unwrap();
        let LoadError::Io(io_error) = &error else {
            panic!("expected an I/O error, got {error}");
        };
        assert_eq!(io_error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("missing"), "{error}");

        let dir = directory(&[("index.html", "page"), ("assets/app.wasm", "wasm")]);
        let site = WebSite::load(dir.path(), DEFAULT_MAX_SIZE).unwrap();
        assert_eq!(&site.get("index.html").unwrap().body[..], b"page");
        let wasm = site.get("assets/app.wasm").unwrap();
        assert_eq!(wasm.content_type, "application/wasm");
        assert!(wasm.etag.starts_with('"') && wasm.etag.ends_with('"'));
    }

    #[test]
    fn hidden_files_and_directories_are_not_loaded() {
        let (_dir, site) = site(&[
            ("index.html", "page"),
            (".env", "secret"),
            (".git/config", "x"),
            ("assets/.hidden", "x"),
            ("assets/app.js", "js"),
        ]);
        assert!(site[0].1.get("assets/app.js").is_some());
        for hidden in [".env", ".git/config", "assets/.hidden"] {
            assert!(site[0].1.get(hidden).is_none(), "{hidden}");
            let response = respond(&head("GET", &format!("/{hidden}")), &site);
            assert_eq!(response.status, 404, "{hidden}");
        }
    }

    #[test]
    fn pages_over_the_size_limit_are_rejected() {
        let dir = tempdir::TempDir::new();
        std::fs::write(dir.path().join("index.html"), "12345").unwrap();
        std::fs::create_dir(dir.path().join("assets")).unwrap();
        std::fs::write(dir.path().join("assets/app.js"), "678").unwrap();

        assert_eq!(load_files(dir.path(), 8).unwrap().len(), 2);
        let error = load_files(dir.path(), 7).err().unwrap();
        assert!(
            matches!(&error, LoadError::Invalid(m) if m.contains("limit")),
            "{error}"
        );

        // A file larger than its metadata said is read only one byte past the
        // remaining budget, never in full.
        let loader = Loader {
            files: HashMap::new(),
            ancestors: Vec::new(),
            size: 5,
            max_size: 7,
        };
        let body = loader.read_file(&dir.path().join("index.html"), 0).unwrap();
        assert_eq!(body, b"123");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_loops_are_skipped_and_other_links_followed() {
        use std::os::unix::fs::symlink;

        let dir = directory(&[("index.html", "page"), ("sub/app.js", "js")]);
        let shared = tempdir::TempDir::new();
        std::fs::write(shared.path().join("lib.js"), "lib").unwrap();
        // Two links to the root would recurse 2^depth times without the check.
        symlink(dir.path(), dir.path().join("a")).unwrap();
        symlink(dir.path(), dir.path().join("b")).unwrap();
        symlink(dir.path().join("sub"), dir.path().join("sub/again")).unwrap();
        symlink(shared.path(), dir.path().join("shared")).unwrap();
        symlink(dir.path().join("sub/app.js"), dir.path().join("linked.js")).unwrap();

        let site = WebSite::load(dir.path(), DEFAULT_MAX_SIZE).unwrap();
        let mut keys: Vec<_> = site.files.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["index.html", "linked.js", "shared/lib.js", "sub/app.js"]
        );
    }

    #[test]
    fn request_paths_resolve_to_loaded_files_only() {
        let (_dir, site) = site(&[
            ("index.html", "root"),
            ("sub/index.html", "sub"),
            ("a b.js", "x"),
        ]);

        for (target, expected) in [
            ("/", Some("root")),
            ("/index.html?v=1", Some("root")),
            ("/sub/", Some("sub")),
            ("/a%20b.js", Some("x")),
            ("/../index.html", None),
            ("/sub", None),
            ("relative", None),
            ("/bad%zz", None),
        ] {
            let response = respond(&head("GET", target), &site);
            match expected {
                Some(body) => {
                    assert_eq!(response.status, 200, "{target}");
                    assert_eq!(response.body.unwrap(), body.as_bytes(), "{target}");
                }
                None => assert_eq!(response.status, 404, "{target}"),
            }
        }
    }

    #[test]
    fn most_specific_active_mount_owns_its_whole_subtree() {
        let root = directory(&[
            ("index.html", "gui"),
            ("docs/index.html", "fallback"),
            ("docs/hidden.js", "root only"),
            ("docs-other/index.html", "other"),
            ("egui-states/transfer/ticket", "private"),
        ]);
        let docs = directory(&[
            ("index.html", "docs"),
            ("gui/index.html", "guide"),
            ("api/index.html", "parent"),
            ("api/other", "docs only"),
        ]);
        let api = directory(&[("index.html", "api")]);
        let web = mounts::WebMounts::new(Some(root.path())).unwrap();
        web.start("/docs/api/", Some(api.path()), None).unwrap();
        web.start("/", None, None).unwrap();
        web.start("/docs", Some(docs.path()), None).unwrap();
        let routes = web.routes();
        for (target, expected) in [
            ("/", "gui"),
            ("/docs/", "docs"),
            ("/docs/gui/?v=2", "guide"),
            ("/docs/api/", "api"),
            ("/docs/api/?next=%2Fguide", "api"),
            ("/%64ocs/index.html", "docs"),
            ("/docs-other/", "other"),
        ] {
            let response = respond(&head("GET", target), &routes);
            assert_eq!(response.body.unwrap(), expected, "{target}");
        }
        for target in [
            "/docs/hidden.js",
            "/docs/api/other",
            "/docs/../index.html",
            "/docs/%2e%2e/index.html",
            "/docs%2Fapi/",
            "/docs%2fapi",
            "/docs%2Fhidden.js",
            "/docs/%2Findex.html",
            "/docs%5Cindex.html",
            "/docs%252Findex.html",
            "/docs/%zz",
            "/egui-states/transfer/ticket",
            "/egui-states%2Ftransfer/ticket",
            "/%65gui-states/transfer/ticket",
        ] {
            assert_eq!(
                respond(&head("GET", target), &routes).status,
                404,
                "{target}"
            );
        }
        for mount in ["/egui-states/transfer", "/egui-states/transfer/files/"] {
            assert!(web.start(mount, Some(api.path()), None).is_err());
        }
        let redirect = respond(&head("HEAD", "/docs/api?x=a%20b"), &routes);
        assert_eq!(redirect.status, 307);
        assert_eq!(redirect.location.as_deref(), Some("/docs/api/?x=a%20b"));
        assert!(redirect.body.is_none());

        web.stop("/docs/api").unwrap();
        web.stop("/docs/").unwrap();
        let request = head("GET", "/docs/");
        assert_eq!(respond(&request, &web.routes()).body.unwrap(), "fallback");
        // A connection accepted before the changes still sees its original table.
        assert_eq!(respond(&request, &routes).body.unwrap(), "docs");
    }

    #[test]
    fn revalidation_distinguishes_files_at_the_same_url_across_mounts() {
        let root = directory(&[("index.html", "gui"), ("docs/index.html", "root")]);
        let docs = directory(&[("index.html", "docs")]);
        let modified = std::time::SystemTime::now();
        for path in [
            root.path().join("docs/index.html"),
            docs.path().join("index.html"),
        ] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
        let web = mounts::WebMounts::new(Some(root.path())).unwrap();
        web.start("/", None, None).unwrap();
        let mut request = head("GET", "/docs/");
        request.if_none_match = Some(respond(&request, &web.routes()).file.unwrap().etag.clone());
        web.start("/docs", Some(docs.path()), None).unwrap();
        assert_eq!(respond(&request, &web.routes()).body.unwrap(), "docs");
        web.stop("/docs").unwrap();
        web.start("/", None, None).unwrap();
        assert_eq!(respond(&request, &web.routes()).status, 304);
    }

    #[test]
    fn concurrent_starts_publish_whole_sites_without_losing_other_mounts() {
        let first = directory(&[("index.html", "first")]);
        let second = directory(&[("index.html", "second")]);
        let web = mounts::WebMounts::default();
        let ready = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let web = &web;
            let ready = &ready;
            for (mount, dir) in [
                ("/", &first),
                ("/docs", &first),
                ("/docs/", &second),
                ("/docs/api", &second),
            ] {
                scope.spawn(move || {
                    ready.wait();
                    web.start(mount, Some(dir.path()), None).unwrap();
                });
            }
        });
        let routes = web.routes();
        assert_eq!(routes.len(), 3);
        assert_eq!(web.pending_changes("/docs"), 0);
        assert_eq!(respond(&head("GET", "/"), &routes).body.unwrap(), "first");
        assert_eq!(
            respond(&head("GET", "/docs/api/"), &routes).body.unwrap(),
            "second"
        );
        let path = web.path("/docs").unwrap().unwrap();
        let current = std::fs::read(path.join("index.html")).unwrap();
        assert_eq!(
            respond(&head("GET", "/docs/"), &routes).body.unwrap(),
            current
        );
    }

    #[test]
    fn stopped_sites_release_data_after_the_last_snapshot() {
        let dir = directory(&[("index.html", "old")]);
        let web = mounts::WebMounts::default();
        web.start("/docs", Some(dir.path()), None).unwrap();
        let routes = web.routes();
        let old = Arc::downgrade(&routes[0].1);
        let body = respond(&head("GET", "/docs/"), &routes).body.unwrap();
        std::fs::write(dir.path().join("index.html"), "new").unwrap();
        web.start("/docs/", None, None).unwrap();
        assert_eq!(web.routes().len(), 1);
        assert!(old.upgrade().is_some());
        drop(routes);
        assert!(old.upgrade().is_none());
        assert_eq!(body, "old");
        let current = Arc::downgrade(&web.routes()[0].1);
        web.stop("/docs").unwrap();
        assert!(current.upgrade().is_none());
        assert_eq!(web.path("/docs").unwrap().as_deref(), Some(dir.path()));
    }

    #[tokio::test]
    async fn too_many_headers_is_answered_with_431() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let mut peer = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let mut request = String::from("GET / HTTP/1.1\r\n");
        for i in 0..=MAX_HEADERS {
            request.push_str(&format!("X-Header-{i}: 1\r\n"));
        }
        request.push_str("\r\n");
        assert!(request.len() < MAX_REQUEST_HEAD);
        peer.write_all(request.as_bytes()).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();

        let Dispatch::Http(_, request) = dispatch(Stream::plain(stream)).await.unwrap() else {
            panic!("expected an HTTP request");
        };
        assert!(matches!(request.0, Err(431)));
    }

    #[tokio::test]
    async fn a_peer_that_stops_reading_releases_the_connection() {
        // Large enough to fill the socket buffers of both peers.
        let page = "x".repeat(64 * 1024 * 1024);
        let (_dir, site) = site(&[("index.html", &page)]);
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let mut peer = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        peer.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();

        let Dispatch::Http(stream, request) = dispatch(Stream::plain(stream)).await.unwrap() else {
            panic!("expected an HTTP request");
        };
        let served = tokio::time::timeout(
            Duration::from_secs(5),
            serve_with_idle_timeout(stream, request, Arc::new(site), Duration::from_millis(200)),
        )
        .await
        .expect("a stalled download must not block the server");
        assert_eq!(served.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[cfg(feature = "tls")]
    #[test]
    fn plain_page_requests_are_redirected_to_the_same_port() {
        let request = |method: &str, path: &str, host: Option<&str>| {
            let mut head = head(method, path);
            head.host = host.map(str::to_owned);
            redirect_location(&head)
        };
        for (host, path, expected) in [
            ("pc-a.local:8091", "/", "https://pc-a.local:8091/"),
            (
                "10.0.0.2:8091",
                "/app.wasm?v=2",
                "https://10.0.0.2:8091/app.wasm?v=2",
            ),
            ("[::1]:8091", "/", "https://[::1]:8091/"),
            // Without a port the browser used port 80, where TLS is served too.
            ("localhost", "/", "https://localhost:80/"),
            ("[::1]", "/x", "https://[::1]:80/x"),
        ] {
            assert_eq!(request("GET", path, Some(host)).as_deref(), Some(expected));
        }
        assert!(request("HEAD", "/", Some("localhost:8091")).is_some());
        for (method, path, host) in [
            ("POST", "/", Some("localhost:8091")),
            ("GET", "/", None),
            ("GET", "relative", Some("localhost:8091")),
            ("GET", "/", Some("user@localhost")),
            ("GET", "/", Some("localhost/evil")),
        ] {
            assert_eq!(
                request(method, path, host),
                None,
                "{method} {path} {host:?}"
            );
        }
    }

    #[test]
    fn methods_and_conditional_requests() {
        let (_dir, site) = site(&[("index.html", "root")]);

        assert_eq!(respond(&head("POST", "/"), &site).status, 405);

        let response = respond(&head("HEAD", "/"), &site);
        assert_eq!((response.status, response.content_length), (200, Some(4)));
        assert!(response.body.is_none());

        let response = respond(&head("HEAD", "/missing"), &site);
        assert_eq!(response.status, 404);
        assert!(response.content_length.is_some());
        assert!(response.body.is_none());
        assert!(respond(&head("GET", "/missing"), &site).body.is_some());

        let etag = site[0].1.get("index.html").unwrap().etag.clone();
        let mut conditional = head("GET", "/");
        conditional.if_none_match = Some(format!("\"other\", {etag}"));
        let response = respond(&conditional, &site);
        assert_eq!(response.status, 304);
        assert!(response.body.is_none());
    }
}
