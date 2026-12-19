# egui-states

[![crates.io](https://img.shields.io/crates/v/egui_states.svg)](https://crates.io/crates/egui_states)
[![docs.rs](https://docs.rs/egui_states/badge.svg)](https://docs.rs/egui_states)

`egui-states` synchronizes typed state between a Rust
[`egui`](https://github.com/emilk/egui) UI and a Python or Rust server over
WebSocket. Native and browser clients use the same state API. The library
handles messages and serialization so application code can work with state
and callbacks.

## Basic concepts

Define the shared state in Rust using state handles and derive `State`:

```rust
use egui_states::{Signal, Value};

#[derive(egui_states::State)]
pub struct CounterState {
    pub count: Value<i32>,
    pub reset: Signal<()>,
}
```

- `Value<T>` stores a value that either side can change. If both change it at
  the same time, the server's change wins; see
  [concurrent writes](docs/architecture.md#concurrent-value-writes).
- `Static<T>` stores a value the server controls and the client reads.
- `Signal<T>` sends a client event to server callbacks without retaining a value.
- `Request<Req, Resp>` sends a request to one server handler, and the client
  gets that handler's answer, or the reason there is none.
- `Query<Req, Resp>` is the reverse: the server asks a question, such as a
  confirmation dialog, and the UI answers it.
- `ValueAtomic<T>` and `StaticAtomic<T>` work like `Value` and `Static` for a
  small copyable value: a number, `bool`, or a fieldless enum with
  `#[derive(egui_states::Atomic)]`. Their `get()` is one atomic load instead
  of a lock, for values the UI reads every frame.

`Value` and `Static` fields (and their atomic variants) start from
`Default::default()`. Give a field another initial value with
`#[state(init = ...)]`; the generated server bindings start from the same value:

```rust
#[derive(egui_states::State)]
pub struct SettingsState {
    #[state(init = 0.5)]
    pub gain: Value<f32>,
    #[state(init = "ready")]
    pub status: Static<String>,
}
```

The expression is evaluated both when the bindings are generated and when the
client starts, so it must give the same value both times: it must not depend
on the environment, the clock, or the target platform.

Nest structs deriving `State` to organize larger state trees. Collections,
numeric buffers, images, custom types, and one-shot transfers are covered in the
[showcase](example/showcase/README.md). A numeric buffer or an image can carry
a typed header that describes it, `Data<f32, Meta>` or `Image<Meta>`, which the
client publishes together with the buffer or pixels; see
[Data and image headers](docs/architecture.md#data-and-image-headers).
A `Data` reads as `None` until the server sets it, so an empty buffer differs
from no data; see [numeric data](docs/architecture.md#numeric-and-image-data).
The client draws an image with nearest-neighbor filtering, which keeps
zoomed-in pixels sharp; `set_texture_options` on an `Image` or `ImageMulti`
changes that, for example to `egui::TextureOptions::LINEAR`, from the next
image the server sends.

Custom structs and enums are marked `#[egui_states::typed]`. Such a type has
one shape in every build: a `#[cfg(...)]` on a field or a variant, and a Serde
attribute that changes the encoding, are compile errors. An enum can carry
data in its variants, such as commands with parameters sent in order through
one `#[state(queue)] Signal<Command>`. In Python, each variant is a frozen
dataclass, created as `Command.Stop()` or `Command.MoveTo(x=1.0, y=2.0)` and
read with `match`; see [enums with data](docs/architecture.md#enums-with-data).

A large image or buffer delays the states the server sends after it. Mark it
`#[state(low_priority)]`, or a substate to mark every image and buffer inside
it, and the server sends it only while no other state waits; see
[send priority](docs/architecture.md#send-priority).

Generate matching server bindings from the same state definition with
`generate_python` or `generate_rust`. Construct the UI state with
`ClientBuilder::new`, which takes the app's egui context for repaints and the
server port, start the server, and call `client.connect()` to synchronize.
Rebuild bindings after changing the state definition; generated files should
not be edited.

On the client, `set` changes a value and `set_signal` also invokes server
callbacks. A `Signal` stores nothing: `emit` sends an event that only runs the
server's callbacks, such as a button press. To bind a widget to a value, `edit` and `edit_signal` pass a copy
of it to a closure and send it only when the closure changed it:

```rust
state.count.edit_signal(|count| ui.add(egui::DragValue::new(count)));
```

On a Python server, `connect` registers a callback for a value's signaled
changes or a signal's events. It returns the callback, so it also works as a
decorator, as do the server's `on_connect`, `on_disconnect`,
`on_connect_request` and `on_client_message`:

```python
@server.states.count.connect
def on_count(count: int) -> None:
    print("count is now", count)


server.states.count.disconnect(on_count)  # when it is no longer needed
```

On a Rust server, `connect` returns a handle that keeps the callback
connected until it is dropped. A callback returns nothing, or the `Result` of
the server methods it calls; an error it returns is
[logged](#logging) with its state:

```rust
let total = server.states.total.clone();
let _on_count = server.states.count.connect(move |count| total.set(count * 2));
```

The client repaints the UI after the server changes a state, once per
received batch of changes; see
[repaints](docs/architecture.md#repaints-and-runtimes).

To rebuild something from a `Data`, `VecState` or `MapState` only when the
server changed it, such as a plot of a large buffer, call `take_changed()`
once per frame before reading. It returns `true` once after each change, and
only this call clears it, so other reads don't interfere:

```rust
if state.samples.take_changed() {
    self.plot = state.samples.read(|samples| downsample(samples));
}
```

`DataMulti` has a flag per key, `take_changed(key)`, which returns `None`
while the key holds no buffer, and `take_any_changed()` for the whole
collection, which also reports a removed key.

A `ValueTake<T>` delivers a one-shot value from the server, which the UI
consumes with `take()`. By default a new value replaces one the UI has not
taken yet. Mark it `#[state(queue)]` to keep every value in arrival order, up
to 100, or `#[state(queue = N)]` for another limit; when the queue is full,
the oldest value is dropped and the client reports it to the server:

```rust
#[derive(egui_states::State)]
pub struct JobState {
    #[state(queue)]
    pub log: ValueTake<String>,
}

while let Some(line) = state.log.take() {
    self.lines.push(line);
}
```

A `Request<Req, Resp>` sends a value to the server and receives the answer
of its handler; `Resp` is `()` when only the outcome matters. One request is
pending at a time, and reading its status takes no lock while it is `Idle`,
`Pending` or `Done`:

```rust
#[derive(egui_states::State)]
pub struct FilesState {
    pub list: Request<String, Vec<String>>,
    pub delete: Request<String>,
}

if ui.button("Open").clicked() {
    state.list.send(folder.clone()); // false while one is pending
}
match state.list.status() {
    RequestStatus::Pending => {
        ui.spinner();
    }
    RequestStatus::Failed(error) => {
        ui.label(error.to_string());
    }
    _ => {}
}
if let Some(files) = state.list.take() {
    self.files = files;
}
```

`take()` moves the answer out once, `get()` copies it and `read()` borrows it;
`cancel()` stops waiting and `clear()` forgets a result. A request that ends
without an answer shows a `RequestError`:

| Error | Why |
|---|---|
| `NotConnected`, `TooLarge` | `send` had no connection, or the value is over 1 MiB; nothing was sent |
| `Disconnected` | the connection ended before the answer |
| `NoHandler` | the server has no handler for the request |
| `Rejected(reason)` | the handler refused the request on purpose |
| `Handler(message)` | the handler raised or panicked, or its answer could not be sent |
| `Protocol(message)` | a message could not be decoded |

On the server, `on_request` sets the one handler of a request; a second call
replaces it. In Python, what the handler returns is the answer, and raising
`RequestRejected` refuses the request without reporting an error; any other
exception goes to the error handler as well:

```python
from egui_states import RequestRejected


@server.states.files.delete.on_request
def delete(name: str) -> None:
    if not os.path.exists(name):
        raise RequestRejected(f"{name} does not exist")
    os.remove(name)
```

In Rust the handler returns the answer, or a `Result` whose `Err` rejects the
request; a panic is logged and reaches the client as a handler error:

```rust
let _list = server.states.files.list.on_request(|folder| {
    let entries = std::fs::read_dir(&folder).map_err(|e| e.to_string())?;
    Ok(entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect())
});
```

The handler runs on a callback worker and holds it while it runs, also while
it waits, for example for the user to confirm. What it changes before it
returns reaches the client before the answer, with the exceptions listed in
[requests](docs/architecture.md#requests).

A `Query<Req, Resp>` is a question from the server that the UI answers, such
as a confirmation dialog. The client holds one question at a time; the server
sends the next one after the answer. One `#[state(queue)]` query can carry
every dialog of an application:

```rust
#[egui_states::typed]
#[derive(Clone, PartialEq)]
pub struct Dialog {
    pub title: String,
    pub text: String,
    pub confirm: bool, // OK and Cancel, or only OK
}

#[derive(egui_states::State)]
pub struct AppState {
    #[state(queue)]
    pub dialog: Query<Dialog, bool>,
}

// `read` marks the question as read; `answer` answers only that one.
let answer = state.dialog.read(|dialog| {
    let mut answer = None;
    egui::Modal::new(egui::Id::unique("dialog")).show(ctx, |ui| {
        ui.heading(&dialog.title);
        ui.label(&dialog.text);
        if ui.button("OK").clicked() {
            answer = Some(true);
        }
        if dialog.confirm && ui.button("Cancel").clicked() {
            answer = Some(false);
        }
    });
    answer
});
if let Some(Some(answer)) = answer {
    state.dialog.answer(answer);
}
```

`answer()` answers only the question `get()` or `read()` saw last, so a click
never answers a question the UI did not show: a `()` question still needs
`get()` or `read()` first. An `answer()` on a question that was never read
returns `false` and logs a warning; one on a question the server withdrew or
replaced after the read returns `false` silently. `is_pending()` is one atomic
load and does not count as a read.

On the server, `ask()` puts a question and blocks until the client answers;
`send()` puts one nobody waits for, such as a notice, and returns at once:

```python
from egui_states import QueryError


def delete(path: str) -> None:
    dialog = server.states.dialog
    try:
        if not dialog.ask(Dialog("Delete", f"Delete {path}?", confirm=True), timeout=60):
            return
    except (QueryError, TimeoutError):
        return
    os.remove(path)
    dialog.send(Dialog("Deleted", f"{path} was deleted.", confirm=False))
```

`ask()` without a timeout blocks until the client answers or disconnects, or
`cancel()` is called: there is no "no handler" case. With the heartbeat
disabled, a client that vanished without closing the connection is not
noticed, so a blocked `ask()` without a timeout stays blocked. After the
timeout the question is withdrawn from the client; an answer that arrived
first wins. The questions of `ask()` and `send()` take their turns in call
order. A `send()` question has no timeout, so one the UI never answers holds
the turn of every later question, `ask()` included, until the client
disconnects or `cancel()` is called. `send()` returns `False` when no client
is connected, the question is over 1 MiB, or the stored `send()` questions
fill the capacity: 1, or 100 with `#[state(queue)]`, or N with
`#[state(queue = N)]`. Errors the client reports for a `send()` question are
logged as errors on the server.

In Python, `ask()` releases the GIL while it waits. On the main thread,
`KeyboardInterrupt`, or another exception a signal handler raises, withdraws
the question and propagates; Python delivers signals to the main thread
only. A question of the wrong type raises `TypeError`. Inside a callback,
`ask()` holds that worker while it waits; the answer needs no worker. In
Rust, `ask(question, timeout)` returns a `Result`, and `QueryError` converts
into `ServerError`, so `?` works in callbacks; do not call it from a thread
of an async runtime. A question that ends without an answer raises
`QueryError`, whose `kind` is a `QueryErrorKind`, or the built-in
`TimeoutError` (`QueryError::Timeout` in Rust):

| Kind | Why |
|---|---|
| `NotConnected` | no client was connected when `ask()` was called |
| `Disconnected` | the connection ended, or another client took it over, before an answer |
| `Cancelled` | `cancel()` withdrew the question |
| `TooLarge` | the question, or the client's answer, is over 1 MiB |
| `Protocol` | a message could not be decoded on either side, or the ids disagree |

When the connection ends, the client drops its question and what it read,
and every waiting `ask()` fails with `Disconnected`; questions are never
carried over to a new connection. A question asked while a new client is being
synchronized waits for the end of the synchronization. What the server
changed before it called `ask()` or `send()` reaches the client before the
question, with the exceptions listed in [queries](docs/architecture.md#queries).

## File transfers

`Download<M>` sends files from the server to the client and `Upload<M>` from
the client to the server, alongside the synchronized state. `M` is typed
metadata sent with each transfer, `()` for none. Each transfer is an offer
that the receiver accepts or rejects, and the receiver chooses where the data
goes: into a file, into a folder for several files, or into memory.

```rust
#[derive(egui_states::State)]
pub struct FilesState {
    pub files: Download,
    pub request: Signal<String>,
}
```

A Python server answers the client's request by sending the file:

```python
@server.states.request.connect
def send(name: str) -> None:
    # The client only names a file; the server decides what it may send.
    server.states.files.send_file(DATA / safe_name(name))
```

and the client shows the offer in `update` and accepts it when the user
asks, choosing a path without stopping the UI. The `Download` endpoint is the
transfer itself: the offer waits on it, its status is `Offered` until it is
answered, and `read_offer` looks at it without taking it, so nothing has to
be kept across frames:

```rust
let files = &state.files;
files.read_offer(|offer| {
    ui.label(offer.name());
    if ui.button("save").clicked() {
        files.accept_with_dialog();
    }
    if ui.button("no").clicked() {
        files.reject("not now");
    }
});
match files.status() {
    TransferStatus::Running => {
        ui.add(egui::ProgressBar::new(files.progress().fraction().unwrap_or(0.0)));
    }
    TransferStatus::Done | TransferStatus::Failed(_) => {
        if ui.button("dismiss").clicked() {
            files.clear();
        }
    }
    _ => {}
}
```

An accept or `reject` answers the offer last read and returns `false` when
there is none to answer. `cancel()` stops a download in any busy state, also
an offer not answered yet, and returns to `Idle`; so does a rejected or
withdrawn offer and a closed save dialog. Data accepted into memory with
`accept_memory` stays until `take_data()`, `clear()`, or the next accept that
starts a transfer; a new offer, and an accept that starts none (the offer is
gone, the endpoint refuses it, or the save dialog is closed), leave it.

An `Upload` is the transfer itself: a send returns at once, `false` while
one is still pending or running, and the endpoint's `status()` and
`progress()` then show how it goes. `cancel()` stops it and `clear()`
dismisses a finished result; both return to `Idle`:

```rust
let upload = &state.upload;
if ui.add_enabled(!upload.is_busy(), egui::Button::new("upload")).clicked() {
    upload.send_file_with_dialog(());
}
match upload.status() {
    TransferStatus::Running => {
        ui.add(egui::ProgressBar::new(upload.progress().fraction().unwrap_or(0.0)));
    }
    TransferStatus::Failed(error) => {
        ui.label(error.to_string());
    }
    _ => {}
}
```

`accept_with_dialog` and `Upload::send_file_with_dialog` come with the `rfd`
feature and show [rfd](https://docs.rs/rfd) file dialogs: on native clients a
save dialog that suggests the file's name, or a folder dialog for several
files; in a browser the download manager saves the data and uploads use the
browser's file picker. Their `_config` variants let a closure adjust the
dialog, for example `|dialog| dialog.add_filter("HDF5", &["h5"])`. On Linux
the dialogs come from the XDG desktop portal; add `rfd = "0.18"` to your own
dependencies with its `wayland` feature to attach them to the window on
Wayland (it needs the system Wayland library to build), or with `gtk3` to use
GTK instead. Without
the feature, `accept_file_with`, `accept_dir_with` and `send_file_with` take
a path from any dialog.

- **The GUI stays responsive.** File data only uses capacity the state
  messages leave free, so a transfer adds about 2 ms to a state update on a
  1 Gbit/s link. The server's `transfer_profile`, a `TransferProfile` in
  Python and in the Rust `ServerOptions`, shifts that balance: `Responsive`
  for slow links such as a VPN, `Balanced` by default, or `Throughput` for a
  client on the same machine.
- **One transfer per endpoint.** A send while an endpoint is busy fails, or
  waits with `wait=True`; on the client it returns `false`. Several files go
  as one transfer with `send_files`.
- **The client tells why an upload failed.** A refusal by the server's
  receiver is `Rejected` with its reason; a server without a receiver is
  `NoReceiver`, and a receiver that raised, panicked or returned an error is
  `Receiver` with its message.
- **Files are saved atomically.** A file appears under its name only once it
  is complete, with the sender's modification time.
- **Browsers** upload `File` objects from a file picker, and download through
  the browser's download manager over HTTP (HTTPS with
  [TLS](#encrypted-connections)) from the server's port, one file at a time or
  as one zip. A browser chooses the location itself.

Transfers end when the connection does and are not resumed. See
[file transfers](docs/architecture.md#file-transfers) for the details.

## Browser clients

The state server can serve several static websites on its WebSocket port.
For example, build the WASM GUI with Trunk into `dist/` and the documentation
with Zensical into `site/`. Configure the documentation to use relative links
or a base path of `/docs/`. The server does not rewrite HTML or asset URLs.

```python
server = StatesServer(web_path="dist")
server.start(8091)
server.start_web("site", mount="/docs/", max_size=512 * 1024**2)
# Only the documentation is in memory. A native GUI can already connect.
server.start_web()  # Load the GUI at /
server.start_web(mount="/docs/")  # Reload after rebuilding the docs
server.stop_web()  # Unload the GUI only
assert server.is_web_running(mount="/docs/")
server.stop_web(mount="/docs/")
```

The same operations are available on Rust `StateServer` and generated
`StatesServer` instances. The constructor's `web_path` is optional in both
languages. You can also supply the root directory on first use.

```rust
use std::path::Path;

server.start_web_at_with_limit("/docs/", Some(Path::new("site")), 512 * 1024 * 1024)?;
server.start_web_at("/", Some(Path::new("dist")))?;
server.start_web_at("/docs/", None)?;
server.stop_web();
assert!(server.is_web_running_at("/docs/")?);
server.stop_web_at("/docs/")?;
```

### Website lifecycle and memory

- Calls without a mount refer only to `/`. Each mount remembers its absolute
  directory and byte limit after stopping. Query the directory with
  `web_path(mount="/docs/")` in Python or `web_path_at("/docs/")?` in Rust.
  Relative directories are resolved when supplied.
- Each start reads that directory into memory. Starting the same mount again
  reloads it or replaces it if a new path is supplied. Failure preserves the
  previous files, path and limit. Changes apply to newly accepted connections.
  A stop waits for a load in progress on the same mount. Existing requests
  can finish, and a browser fetching several assets may see both versions.
  A connection opened in advance can still use its previous routing table
  until it sends a request or the 10-second handshake timeout expires.
- The default **128 MiB per mount** counts file contents. Python's `max_size`
  and Rust's `start_web_at_with_limit` set a limit in bytes. Memory use adds
  up across sites and may temporarily include both snapshots during reload.
- Mounts can start before or after the server starts, including while a GUI
  is connected. Stopping the listener leaves active sites in memory for the
  next server start. Stop each mount to release its files.
- Each directory needs an `index.html`. Names starting with a dot are skipped.
  Symlinks are followed, including links outside the directory, except cycles.
  Only serve trusted builds. Sites on the same origin share access to the
  state WebSocket, subject to the same token and admission checks. Anyone
  who can reach the port can read static files even when a token is set.

### Routing

Mounts are case-sensitive absolute URL paths. A trailing slash is optional
when configuring a mount. Empty segments, `.` and `..` segments, backslashes,
whitespace, control characters, percent escapes, queries and fragments are
invalid in mount names. Request paths are percent-decoded once. Encoded
slashes (`%2F`) in a path return 404 so only literal slashes separate segments.

The most specific active mount wins at a path boundary. A request to `/docs`
redirects to `/docs/` with the query intact (307). Under that mount, `/docs/`
serves `index.html` and `/docs/gui/` serves `gui/index.html`. Only mount roots
redirect. An ordinary directory such as `/docs/gui/` needs the final slash.
A missing file returns 404 even if the root site has that file. `/docs-other/`
still belongs to the root site. Once `/docs/` stops, the root site can serve
its own files under that path again. Redirects and errors use
`Cache-Control: no-store` so clients can see mount changes immediately.
Static files retain ETag revalidation. WebSocket upgrades always take priority.
`/egui-states/transfer` and its subtree are reserved for browser downloads,
even on servers without a download endpoint.

### Connecting a browser client

A WASM client connects back to the host and port its page was loaded from (using
`wss` for HTTPS pages), so a page served this way reaches the server through any
address, tunnel, or forwarded port. Set the client builder's `host` to connect
elsewhere. When a separate development server such as `trunk serve`
serves the page, let it forward the WebSocket to the state server; the showcase's
`Trunk.toml` shows how.

Browsers let any web page open a WebSocket to any address, including a server on
your own machine, so the server checks the page's origin (`scheme://host:port`),
which browsers state in every WebSocket request and pages cannot change. A page
may connect when the server served it, directly or through a proxy that sets
`X-Forwarded-Host` such as `trunk serve`, on an IP address or a name that only
exists on your network: one without a dot (`localhost`, `pc-a`) or ending in
`.local`, `.home.arpa`, `.internal`, or `.localhost`. Other pages are refused
before the handshake, so a site open in your browser cannot take over the
connection. To let other pages connect, list their origins in the
`allowed_origins` option, where `*` matches any scheme, part of the host, or
port: `http://myserver.corp.example:*` allows the page opened by a company
domain name, `http://localhost:3000` a page from another local server. Native clients send no
origin and are not affected; the `token` guards against other programs. An
entry of just `*` turns the check off and lets every page connect, including
local files; any site open in your browser can then connect too, so set a
`token` with it. The option is `allowed_origins` in the Rust `ServerOptions`
and the Python server's constructor.

## Network access

By default the server listens only on `127.0.0.1`, so only clients on the same
machine can connect. To accept clients from other machines, including a browser
opened elsewhere or a port published from a Docker container, pass the address
`0.0.0.0` (or a specific interface) to `start`. Native clients target
`127.0.0.1` unless the client builder's `host` (a host name or IP address) or
`addr` says otherwise.

By default connections are unencrypted, so the optional `token` and all state
data travel in clear text. On a network you do not trust, turn on
[TLS](#encrypted-connections), or keep the server on loopback and reach it
through an SSH tunnel.

### Encrypted connections

With the `tls` option, the server speaks only TLS on its port: `wss://`
WebSockets, and `https://` for the web page and browser downloads. TLS needs
no internet access, so it also works on machines that are offline.

```python
server = StatesServer(tls=True)
print(server.tls_fingerprint())  # 64 hexadecimal digits
server.start(8091, (0, 0, 0, 0))
```

Without a certificate of your own, the server generates one when it is created.
It exists only in memory, so every new server, such as each run of your
program, presents a new one; stopping and starting the same server keeps it.
`tls_fingerprint()` returns its SHA-256 fingerprint, which identifies it.

A native client connects with TLS when its builder is given a `Tls` mode (Rust
crate feature `tls`). The mode parses from text, so it can come straight from
a command-line argument:

```rust
let mode: Tls = arg.parse()?; // "any", "system", or a fingerprint
let (state, client) = ClientBuilder::<AppState>::new(ctx, 8091)
    .host("pc-a.local")
    .tls(mode)
    .build();
```

| Mode | The client accepts | Protects against |
| --- | --- | --- |
| `Tls::Fingerprint(fp)` | only the certificate with this fingerprint | listening, and someone posing as the server |
| `Tls::AcceptAny` | any certificate | listening only |
| `Tls::System` | certificates the operating system trusts for that host | listening, and someone posing as the server |

Pass the fingerprint the server reports to the client, for example as an
argument when you start it; a generated certificate, and so its fingerprint,
is new in every run of the server program. `System` suits a certificate you supply, issued by an authority
installed on the client machines. A client without TLS cannot connect to a TLS
server, nor a TLS client to a plain one, and neither falls back to an
unencrypted connection; `Client::last_error` says why.

A browser decides itself which certificates to accept. Open the page as
`https://host:port/`; a plain `http://` request is redirected there, but
whatever its address carries, such as a token, has by then travelled
unencrypted. With a
generated certificate, the browser shows a warning before the page loads, in
every run of the server program. Before accepting, compare the SHA-256 fingerprint in the
browser's certificate viewer with `tls_fingerprint()`; otherwise someone
on the network could pose as the server, and the browser would only be
protected against listening. To avoid the warning, supply a certificate that
the client machines trust and that lists the name or address the browser
uses, with `tls_cert` and `tls_key` (PEM files). Tools such as
[mkcert](https://github.com/FiloSottile/mkcert) create one, and an authority
to install on the clients, without internet access. A page served by a
separate development server such as `trunk serve` is plain HTTP, so keep TLS
off for that.

The options are `tls`, `tls_cert`, and `tls_key` in the Rust `ServerOptions`
and the Python server's constructor. The Python package always includes TLS;
Rust needs the crate's `tls` feature.

## Lost connections

A connection can break without either side being told, for example when the
client's computer sleeps or the network drops. Each side then treats 20 s
without hearing from the other as a lost connection:

- The server pings the client every 5 s, which clients answer automatically,
  and disconnects a client that stays silent. Server operations waiting for
  that client's acknowledgements are then released.
- The client learns the timeout when it connects. The server sends a small
  keep-alive message every 5 s in which it sent nothing else, so a client that
  hears nothing for 20 s ends the connection with `ConnectionLost`, also in
  the browser, and reconnects if it was built to.

Change the time with `heartbeat_timeout` in the Rust `ServerOptions` or the
Python server's constructor; the pings follow at a quarter of it. It must be at
least 1 s; keep it above the time the largest message takes over the slowest
expected network. `None`
disables the heartbeat on both sides, for example while a debugger holds the
client or the Rust server at a breakpoint.

Viewers have the same heartbeat. A ping waits behind the frame being sent, so
on a slow link a viewer whose frames take longer than the timeout is dropped
as silent, as the active client would be. A viewer that the server
disconnects or stops while one of its frames is still being written is
dropped without a close frame and reports `ConnectionLost` instead of
`ClosedByServer` or `ServerStopped`; with `Reconnect` it then tries again.

By default a client connects only when `client.connect()` is called, also
after a connection ended. Build it with `.reconnect(Reconnect::default())` to
have it connect again by itself, for example while the Python server
restarts:

```rust
let (state, client) = ClientBuilder::<AppState>::new(ctx, 8091)
    .reconnect(Reconnect::default())
    .build();
client.connect();
```

After the first `connect()`, a client that cannot reach the server, loses the
connection or sees the server stop tries again after 0.5 s, waiting twice as
long after each failed attempt up to 5 s. A client refused as `Busy` tries
every 5 s. Other causes, such as a version mismatch, a refusal, or another
client taking over, wait for `connect()` as before. Between attempts
`get_state()` reports `Reconnecting`; `connect()` tries at once and
`disconnect()` stops. The waits can be set in `Reconnect`; each is at least
100 ms. Each connection synchronizes every state from the
server, so what the UI changed while disconnected is replaced. A request that
was pending when the connection ended fails with `Disconnected`; requests are
never carried over to a new connection.

## Clients and viewers

The server serves one active client, which changes states, sends signals,
requests and transfers, and answers the server's questions. Next to it the
server can admit passive clients, viewers that watch the same states without
changing them. Viewers are off by default: `max_passive_clients` in the Python
server's constructor (the same field in the Rust `ServerOptions`) sets how
many the server admits.

A client asks for a role when it connects: `client.connect()` asks for
`Role::Active`, `client.connect_as(Role::Passive)` for a viewer's role. The
server grants one by its `client_policy` (the same name in Python and Rust):

| Policy | Asks for the active role while one is connected | Asks for the passive role |
|---|---|---|
| `Replace` (default) | takes over; the connected one is closed as `Replaced` | becomes a viewer, or is refused as `Full` at the limit |
| `Reject` | is refused as `Busy` | the same |
| `Passive` | becomes a viewer, or is refused as `Full` at the limit | the same |

`Passive` needs `max_passive_clients` above 0; creating the server fails
otherwise. A client that vanished without closing its connection, such as a
sleeping laptop, keeps its place until the heartbeat drops it, 20 s by
default; with the heartbeat disabled, call `disconnect_client` to free the
place.

`client.role()` returns the granted role, or before any grant the one asked
for. A viewer keeps its role after its connection ends, and automatic
reconnecting asks for the role of the last `connect` or `connect_as` call
that took effect; to change the role, call `disconnect()` first. On a viewer
a write changes nothing locally and sends nothing: a `Value` set is dropped,
a `Request` ends as `Failed(RequestError::Passive)` and an upload as
`Failed(TransferError::Passive)`. A UI can check the role once at its top and
disable its widgets:

```rust
ui.add_enabled_ui(client.role() == Role::Active, |ui| {
    // The application's widgets.
});
```

A viewer receives every state the active client receives: values, statics,
collections, data, images and takes. Its thread sends the first change after
a quiet time at once. After a turn that sent something it starts the next
turn at once when more is already waiting, and otherwise looks again 2 ms
later instead of waiting to be woken, so the changes of a burst go out
together: of a state sent as a whole a viewer may see the newest content
instead of every intermediate one, always ending on the final one, while
partial updates are queued and arrive in order. The server encodes a bulk
set, a partial update, a take or a take's removal or reset once and shares
the bytes between the active client and the viewers; a single-item change
of a collection is copied once for all viewers; a `Value`, a `Static` and a
whole `VecState` or `MapState` set are encoded by each viewer's thread from
a snapshot of the state. When the server changes a state faster than a
viewer reads, the viewer skips to the newest content instead of falling
behind, and a slow viewer does not hold up the active client. A viewer makes
a producer wait only while it copies a snapshot under the state's lock, when
it joins or falls back to a snapshot. For a `Data`, an `Image`, one key of a
keyed state or a cached take that copy is as large as the content, so a
producer of that state, and through it the active client, waits for one
such copy. Takes reach viewers
in order but only best effort: a take state keeps the newest 16 takes for a
viewer, and at most 64 MiB of them, and drops the oldest beyond that, and the
viewer's thread sends one take of a bulk take state per turn, so a viewer
that falls behind loses the oldest takes. It starts again from the cached
takes only after 4096 waiting removals and resets, or after a cached take,
a removal or a reset that was not encoded for the viewers because one joined
while it was made. A slow
viewer costs the server memory of up to about three times
each state's size (64 KiB at least) plus the frame it is writing, and for
each take state up to 16 takes and 64 MiB of them (the newest take is kept
however large it is) plus up to 4096 removals and resets. For a keyed state
each viewer also keeps a small record per key, so a state with very many
small keys costs more than that. A viewer
receives no queries and no file transfers. Repaint requests reach viewers
too. Each viewer is served by a thread of its own, so a server that admits
many viewers runs as many threads.

The server describes each client with a `ClientInfo`: its `address`
(`ip:port`), the `role` it was granted and the `description` it gave. The
connect and disconnect callbacks receive it for active and passive clients
alike, `clients()` lists the active client first and then the viewers in the
order they joined, and `disconnect_client(client)` disconnects that client if
it is still connected; without an argument it disconnects the active client.
`is_connected()` tells whether an active client is connected: a server with
only viewers waits for nobody. Two infos are equal when they describe the
same connection:

```python
from egui_states import ClientInfo


@server.on_connect
def connected(client: ClientInfo) -> None:
    print("connected:", client.address, client.role, client.description)


@server.on_disconnect
def disconnected(client: ClientInfo) -> None:
    print("left:", client.address)
```

In Rust the callbacks are `StateServer::on_connect` and `on_disconnect`, taking
a `Fn(ClientInfo)`, and `disconnect_client` takes an `Option<&ClientInfo>`.

The connect and disconnect callbacks of all clients run one at a time, in the
order the clients came and went, so a client's `on_disconnect` never runs
before its `on_connect` has returned. The price is that a slow callback holds
up every other client's: a viewer's `on_connect` that takes seconds delays the
active client's `on_disconnect` by as much, which is where an application
usually stops work when the operator leaves. Keep these callbacks short, and
hand long work to another thread.

To decide per client, register a connect-request callback. The server then asks
it for every client that passed the handshake, instead of applying the policy:

```python
from egui_states import ConnectRequest


def decide(request: ConnectRequest) -> bool:
    return not measurement_running  # True lets request.address in


server.on_connect_request(decide)
```

The request also tells the `role` the client asks for and its
`description`.

The callback may block, for example while the user of the connected client
answers a prompt, for up to `connect_request_timeout` (5 s by default); a
client not decided by then is refused. Check `request.is_pending()` to stop
waiting when the client leaves or the time runs out. Requests are decided one
at a time, and the connected client is unaffected meanwhile. A waiting client
sends nothing, and what its UI changes meanwhile is dropped, as while
disconnected. In Rust the callback is `StateServer::on_connect_request`.
Requests of viewers are decided in the same line, so many reconnecting viewers
can delay the operator's request; a viewer refused as `Full` waits its
`busy_delay` before it tries again.

On the client, `get_state()` reports `Connecting` during an attempt,
`WaitingForApproval` while the server's callback decides, then `Connected`.
After `Failed`, `Disconnected` or `Reconnecting`, `last_reason()` returns why
as a `CloseReason`, such as `Unreachable`, `Timeout`, `VersionMismatch`,
`TokenRejected`, `Busy`, `Refused`, `Replaced`, `ClosedByServer`,
`ServerStopped`, `ConnectionLost`, `Full` or `InvalidSettings`, and
`last_error()` describes it in words. An attempt the server does not answer
fails after the client builder's `connect_timeout` (10 s by default). The
server sends its reasons in the WebSocket close frame, so browser clients
receive them too.

A client can describe itself with `ClientBuilder::description`, a label of at
most 128 bytes sent with every handshake; a longer one fails every attempt
with `InvalidSettings` before a connection is opened. The error reports a
viewer sends reach `on_client_message` like those of the active client, but
at most 16 of one viewer wait for the callback, or for the log without one;
the server drops the rest and logs how many.

## Logging

The server reports what happens to connections through each language's
standard logging: a client that connects or leaves is an info message, one
that is rejected, misbehaves or is lost a warning, and a failure of the server
or the application an error. Debug messages add routine details, such as a
failed TLS handshake.

- Python: the `egui_states` logger of the `logging` module. Without any
  logging configuration, Python prints warnings and errors to stderr; set the
  logger's level or add handlers as for any library:

  ```python
  import logging

  logging.getLogger("egui_states").setLevel(logging.ERROR)
  ```

- Rust: the [`log`](https://docs.rs/log) crate, target `egui_states`. The
  messages go to the logger the application installs, such as `env_logger`
  (`RUST_LOG=egui_states=warn`), `fern` or `tracing-subscriber`, and nowhere
  without one.

A callback that fails is logged as an error that names its state. In Python
it shows the call with its arguments (shortened), followed by the traceback;
in Rust it shows where the callback was connected, the value it received
(shortened, and read from the received bytes, so state types need no `Debug`)
and the error it returned, or its panic message:

```text
Callback error in Value root.values.title: on_title('hello') raised ValueError: bad title
Callback error in Value root.values.title: callback at src/callbacks.rs:118:32 failed for "hello": value is too large
```

A Python server can take these errors itself with `error_handler`, for example
to show them in the UI; they are then not logged. The handler receives a
`CallbackError` with this message, the state's path as `state`, the callback
as `callback` and the raised exception as its cause.

The Rust client logs to the same `log` target, natively and in the browser: a
connection that failed is an error, one that was lost a warning, and the
attempts of a reconnecting client are debug messages. `last_error()` holds the
same description for the UI.

The client also reports its own errors to the server, such as a value it
could not send. They arrive through `on_client_message`, whose callback
receives the client's `ClientInfo` and the text, or are logged as warnings
that name the client's address and role, cut to 300 characters, when no
callback is registered.

## Examples

Start with the counter, then explore individual features in the showcase.
Each example includes run commands and links to its state, UI, and server code.

| Example | Demonstrates | GUI |
| --- | --- | --- |
| [Counter](example/counter/README.md) | A shared count and reset signal | Native |
| [Showcase](example/showcase/README.md) | State types, collections, buffers, and images | Native and browser |

Both examples work with either a Python or Rust server and generate bindings
when built.

## Cargo features

- `client` (default): egui state handles and `ClientBuilder`.
- `server`: native Rust server API.
- `build_scripts`: Python and Rust binding generators.
- `python`: PyO3 support for building the Python extension.
- `tls`: encrypted connections for the server and native clients (see
  [encrypted connections](#encrypted-connections)).

See the [API reference](https://docs.rs/egui_states),
[synchronization model](docs/architecture.md), and [test commands](tests/README.md)
for further details.
