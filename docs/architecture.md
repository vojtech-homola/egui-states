# Architecture

`egui-states` derives a synchronized state tree from Rust types and exposes the
same tree to an egui client and either a Rust or Python server. Applications use
typed state handles; the library owns the WebSocket messages, serialization,
and synchronization bookkeeping.

## From a state type to two peers

1. A Rust struct derives `State`. Its field names become path segments below
   `root`, and each state handle contributes its kind and value type to a stable
   layout hash.
2. `ClientBuilder` walks that type to create client handles and the message
   dispatch table.
3. `generate_python` or `generate_rust` walks the same state definition from a
   build script or a generator executable and writes matching server bindings.
4. The peers always compare the wire-protocol version during the WebSocket
   handshake. They can also compare an application version and token when those
   checks are configured. Before that, the server refuses the WebSocket upgrade
   of a browser page whose `Origin` it does not allow; native clients send no
   `Origin`. With TLS on, every connection first completes a TLS handshake,
   which sits below the WebSocket and does not change the wire protocol. The
   server tells TLS from plain connections by their first byte and answers a
   plain one itself: a browser page request with a redirect to `https://`,
   anything else with `426 Upgrade Required`.

Generated bindings should not be edited. Their contents and layout hash are
derived from the shared Rust state definition. The layout hash is not enforced by
default; applications can pass `ClientBuilder::get_version_hash()` as the
client application version and the generated `StatesServer::VERSION_HASH` as
the server version to reject mismatched state trees during the handshake.

A value type marked `#[egui_states::typed]` is described once, and the
description does not depend on the build: the generated bindings and the
type's hash come from it, while Serde encodes the type as the build compiled
it. So the two must not differ by build. A `#[cfg(...)]` on a field or a
variant of a typed type is a compile error, as are Serde attributes that
change the encoding (`skip`, `flatten`, ...) and any Serde attribute inside
`cfg_attr`. A `#[cfg(...)]` on the whole type is fine; a member that only some
builds need stays in every build, as an `Option` for example.

The state definition can be imported from a library crate or compiled from the
same source module into both the GUI and build-script crates. See the
[counter build script](../example/counter/gui/build.rs) for a shared source
module and the [showcase build script](../example/showcase/gui/build.rs) for
an application library imported by a separate GUI launcher package.

## Admitting a client

The server serves one active client and up to `max_passive_clients` passive
ones. A new connection goes through these steps; the first that refuses it closes the connection with a WebSocket close
code from the application range and a readable reason, which the client reports
as a `CloseReason`.

1. A browser page's origin is checked during the WebSocket upgrade; a page the
   server does not allow gets HTTP 403, before any close code can be sent.
2. The handshake is checked: protocol version (4000), token (4002), then
   application version (4001). The token comes before the application version,
   and the reason sent to the client does not say what the server expects, so a
   client without the token learns nothing about the version. The server's log
   has the details. In the same frame as its handshake the client sends a
   `Join` message with the role it asks for, active or passive, and an optional
   description of at most 128 bytes. The handshake keeps its layout, so a
   client of another protocol version is still told so (4000). A handshake
   without `Join` in its frame is dropped at once, and a description that is
   longer or not UTF-8 is refused with 4004; the client checks its description
   itself before it connects and reports `InvalidSettings` instead.
3. If a connect-request callback is registered, the server sends
   `ConnectPending` with the time the decision may take, and the client reports
   `WaitingForApproval` and waits that long. Requests are decided one at a
   time; the next one is raised only after the previous client was served or
   refused. A refusal, a callback that fails, or a decision that is not made in
   time closes the client with 4004. The server watches a waiting client all
   the while: one that leaves ends its request, also while it waits for its
   turn, and a later answer is ignored. A waiting client sends nothing until
   the server's first synchronization message; one that does is refused.
4. The role is decided. A client that asks for the passive role becomes
   passive while the server has room for one more passive client, and is
   refused with 4008 otherwise, which it reports as `Full`. A client that
   asks for the active role gets it when no active client is connected or
   the connect-request callback approved it; otherwise the policy decides:
   `ClientPolicy::Replace` gives it the active role, `ClientPolicy::Reject`
   refuses it with 4003, and `ClientPolicy::Passive` makes it passive, or
   refuses it with 4008 at the limit. An approval means "accepted in the role
   asked for": it never lifts the limit of passive clients. The decision is
   made where the run loop publishes connections, so no other client can
   take the seat in between.
5. An active client: the connected one, if any, is closed with 4005, and the
   new one is synchronized. The first message of the accepted connection is
   `Role`, the role the server granted; the transfer limits, the heartbeat
   timeout and the synchronization follow. The connection's writer sends the
   first three in its first frame, before anything of the shared queue, so a
   producer that still saw the replaced client and queued after the queue
   was cleared cannot get ahead of them. The client records the granted role
   before it applies any state message.
6. A passive client is handed to a thread of its own (see "Passive
   clients"), which sends `Role` and the heartbeat timeout first and then a
   snapshot of every state. If the thread cannot start, the client is closed
   with 4006 and no callback runs for it.

The server also closes with 4006 when it disconnects a client or fails to
synchronize a new client, and with 4007 when it stops. A client that stops
answering is dropped by the heartbeat without a close frame, as it no longer
reads; the client then reports `ConnectionLost`, as it does when the server
goes silent for the heartbeat timeout. A client attempt that gets no
answer at all fails with `Timeout` after the client's connect timeout.

A client built with reconnecting starts a new attempt by itself only after
causes that can pass: an unreachable server, a timeout, a lost connection or a
stopped server (4007), with a wait that doubles up to a maximum, and a busy
server (4003) or one that admits no more passive clients (4008), with a wait
of its own. A busy server frees its place once the heartbeat drops a client
that vanished. The client does not retry 4006: the server disconnecting it
would otherwise be undone at once. An automatic attempt asks for the role of
the last `connect` or `connect_as` call.

## State directions

- `Value` is stored by both peers. Either peer can replace it; signaling an
  update also schedules registered server callbacks. When both write at the
  same time, the server wins; see
  [Concurrent `Value` writes](#concurrent-value-writes).
- `Static`, collections, `Data`, and `Image` are controlled by the server and
  read by the client.
- `Signal` carries an event from the client to server callbacks without
  retaining a value. A Rust server may also emit it directly to its local
  callbacks.
- `Request` carries a request from the client to one server handler and its
  answer back; see [Requests](#requests).
- `Query` is the reverse: a question from the server that the client UI
  answers; see [Queries](#queries).
- `ValueTake` and `DataTake` carry a server-to-client value that the client
  consumes once. `DataMultiTake` maintains the same lifecycle independently
  for each numeric key.
- `Download` sends files from the server to the client and `Upload` from the
  client to the server; see [File transfers](#file-transfers). They hold no
  value and are never synchronized.

## Concurrent `Value` writes

The server is authoritative. When the server program and the user change the
same `Value` or `ValueAtomic` at the same time, the server's write wins: the
program driving the server takes precedence over a human editing the UI.

Each server write stays pending until the client acknowledges it, and so does
the synchronization sent when a client connects. A client write that reaches
the server while a server write is still pending was made before the client
applied that server value, so the server discards it. The stored value stays
unchanged, no callback runs (not even for `set_signal`), and neither peer
reports anything. The client then receives the pending server value and
replaces its local copy, so both peers end with the server's value and the
user's edit is lost. Because the synchronization on connect is pending as well,
edits made before the client received the server's state cannot overwrite it.
A server write made while a client is connecting, before that value is
synchronized, is not sent on its own: the synchronization carries it, so one
pending message stands for it.

A client write is therefore discarded when it arrives within about one network
round trip after a server write. A server that sets a `Value` continuously, for
example a progress indicator or a live measurement, leaves the user little or
no chance to change it, especially over a slower network. Store values that the
server streams in a `Static`, and send user requests to change them as a
`Signal`, which the server never discards; the server callback then decides
whether to apply the request. When the UI needs to know the outcome, a
[`Request`](#requests) answers it.

## Callback delivery modes

Signals and signaled `Value` changes use one of two server-side modes:

- Single mode, the default, coalesces pending changes for a state to the
  latest value while a callback for that state is outstanding.
- Queue mode, `#[state(queue)]` on the field or `StatesCreator::queue` in a
  hand-written `State`, preserves every change and delivers them in order.

The mode is set in the state definition and passed to the server by the
generated bindings; the client type is the same in both modes. Server code can
switch it at runtime with `signal_set_to_queue` and `signal_set_to_single`,
which override the definition until the next switch. Switching to single mode
keeps only the newest of the queued changes. Server events (logging, connect,
disconnect, client messages) and transfer endpoints always stay in queue mode.

Callbacks for different states may run concurrently when the server has more
than one signal worker. A callback handle owns its registration; dropping the
handle disconnects it. In the native Rust server, neither state handles nor
callback handles keep the server alive, so callbacks may capture state handles
without forming a cycle; the server stops when its last `StateServer` is
dropped.

`connect_previous` receives the value last delivered to that callback. In
single mode this is not necessarily the immediately preceding network update:
if `a -> b -> c` coalesces to `c`, the callback receives `(c, a)`.

## Requests

A `Request<Req, Resp>` is a client-to-server request with one answer; the
reverse, a question from the server, is a [`Query`](#queries). The
client keeps one request pending at a time; its status kind is an atomic, so
`status()`, `is_busy()` and `is_free()` take no lock for `Idle`, `Pending`
and `Done`.

| Client status | Reached by |
|---|---|
| `Idle` | nothing sent yet, `take()`, `cancel()`, `clear()` |
| `Pending` | an accepted `send()` |
| `Done` | the answer arrived |
| `Failed(error)` | the request ended without an answer |

Each accepted `send()` takes the next request number of the field, and the
answer carries it back. The client takes an answer only while it is
`Pending` with that number, so a late answer to a cancelled request is
dropped. `cancel()` returns to `Idle` and tells the server, which skips the
request if its handler has not started; a handler that is already running
finishes and its answer is dropped. A new request can be sent at once, so the
server briefly holds the cancelled request running and the new one waiting.

On the server, a request goes through the callback workers like a signal in
single mode: requests to one state run one at a time, and a handler holds its
worker for as long as it runs. The request id stays registered for as long
as the server lives, whether or not the state's handles do, so a request
waiting for a worker is answered even when its handler is removed meanwhile.
Only removing the handler ends it: in Rust, dropping the handle `on_request`
returned, not dropping the `Request`. A request that arrives without a
handler is answered with `NoHandler` at once, without a worker.

| Server side | Client sees | Reported on the server |
|---|---|---|
| the handler returns | `Done` | no |
| Python raises `RequestRejected`, Rust returns `Err` | `Failed(Rejected(reason))` | no |
| Python raises anything else, Rust panics | `Failed(Handler(message))` | yes |
| the answer does not encode, or is over 1 MiB | `Failed(Handler(message))` | yes |
| the request does not decode, or the server knows no request with its id | `Failed(Protocol(message))` | yes |
| no handler | `Failed(NoHandler)` | no |

The server sends a failure message, a reason, an exception text or a panic
message, with at most 4096 bytes: a longer one is cut on a character boundary
and ends with `…`, so it stays far below the WebSocket message limit.

When a connection ends, the client fails a pending request with
`Disconnected` and keeps a finished result. The server drops the waiting
request with the other pending changes, and a per-state generation drops the
answer of a running one, so it never reaches a later connection.

The messages travel on the normal lane, and an answer is not acknowledged.
Each connection has one ordered normal lane, every normal-lane `set` queues
its message before it returns, and the worker queues the answer after the
handler returns. What the handler changed before it returned therefore
reaches the client before the answer, with these exceptions:

| Change made in the handler | Before the answer? |
|---|---|
| `Value`, `Static`, `ValueTake`, `VecState`, `MapState` | yes |
| normal-lane `Data*` and `Image*` sets, fills, headers and unsplit updates | yes |
| `Image` update split with `max_lines` that does not wait | no, for the parts after the first |
| any `low_priority` state | no: its lane is sent only while the normal lane is idle |
| file transfer data | no: it has a channel of its own |
| a change made while a new connection is still being synchronized | no: the synchronization sends it later |
| work handed to another thread without waiting for it | no |

## Queries

A `Query<Req, Resp>` is a server-to-client question that the client UI
answers. The server's `ask()` blocks until the outcome, and `send()` puts a
question nobody waits for. The client holds one question at a time, so the
server sends the next one only after the shown one ended.

| Direction | Message | Carries |
|---|---|---|
| server → client | `Query` | state id, question type, number, the question |
| server → client | `QueryWithdraw` | state id, number |
| client → server | `QueryAnswer` | state id, answer type, number, the answer |
| client → server | `QueryFailed` | state id, number, `TooLarge` or `Protocol`, a message |

The question numbers of a field start at 1, skip 0 when they wrap (0 means
"none" on the client) and are never reset, not even across connections, so a
stale number cannot match within one server process.

On the server one lock, the lane, takes every decision, and every message is
sent while it is held, so the order on the normal lane is the order of the
decisions. The lane holds the question the client shows, the questions that
wait in call order, and the outcomes their `ask()` has not collected yet:

| Operation | Effect |
|---|---|
| `ask()` | over 1 MiB → `TooLarge`, also without a client; no client → `NotConnected`; otherwise it waits for its turn, then for the outcome |
| `send()` | `false` when too large, without a client, or when the stored `send()` questions fill the capacity (1, 100 with `queue`, or N); otherwise it waits for its turn |
| the turn comes | while the connection is synchronized and nothing is shown, the next waiting question is sent |
| timeout, Python signal | a shown question is withdrawn and the next one sent; a waiting one is removed and nothing is sent; an outcome decided first wins |
| an answer | for the shown number only, others are dropped; an `ask()` gets it, the answer to a `send()` is dropped |
| a failure from the client | an `ask()` gets `TooLarge` or `Protocol`; for a `send()` the server logs an error |
| `cancel()` | withdraws the shown question; every `ask()` gets `Cancelled`, the `send()` questions are dropped |
| the connection ends | every `ask()` gets `Disconnected`, nothing is sent |

Every end of a `send()` question frees its place in the capacity: an answer,
a failure, `cancel()` and a disconnect. The `ask()` questions do not count.

An `ask()` without a timeout ends only with the client's answer or failure, a
disconnect, or `cancel()`: there is no "no handler" case. With the heartbeat
disabled, a client that vanished without closing the connection is not
noticed, so such an `ask()` stays blocked. A `send()` question has no timeout
either, so one the UI never answers holds the turn of every later question,
`ask()` included, until the client disconnects or `cancel()` is called.

The client stores the question and its number; `is_pending()` reads the
number, one atomic. `read()` and `get()` record the number they saw, and
`answer()` sends only when the question held now has that number, so the UI
never answers a question it did not show: a `()` question still needs
`get()` or `read()` first. An `answer()` on a question that was never read
returns `false` and logs a warning, as the server would otherwise wait
without a hint; one on a question withdrawn or replaced after the read
returns `false` silently. A question that does not decode is
answered with `QueryFailed(Protocol)`, and an answer over 1 MiB with
`QueryFailed(TooLarge)`, so the server's `ask()` never waits for good. The
client answers a question for an id it does not know the same way, as the
server does for requests. A withdrawal of a number the client does not hold
is ignored. When the connection ends the client drops the question and the
recorded number, so a restarted server that numbers from 1 again is not
answered by an old read.

Every race is decided under the lane lock:

| Race | Outcome |
|---|---|
| answer and timeout | the first to take the lock wins; an answer that came first is returned even after the deadline, and after a timeout the late answer is dropped |
| answer and `cancel()` | the same; a cancelled question's answer is dropped |
| answer and Python `KeyboardInterrupt` | like a timeout; an outcome decided first is dropped, and the interrupt propagates |
| answer and disconnect | the reader stops before the questions fail, so an answer it handled wins; otherwise `Disconnected` |
| timeout or `cancel()` of a waiting question | it is removed and never sent |
| withdrawal, then the next question | both are sent one after the other under the same lock; the client handles them in order |
| the client answers n while the server withdraws n | the server drops the answer; the client ignores the withdrawal, as it holds nothing, then shows n+1 |
| the UI reads n, the server withdraws n and sends n+1, then the UI clicks | `answer()` refuses, as n+1 was not read |
| `ask()` while a new connection is synchronized | the question waits and is sent right after the sync; if the sync fails, it fails with `Disconnected` |
| `disconnect_client()` or `stop()` | new calls get `NotConnected` or `false`; queued questions fail with `Disconnected` |
| another client takes over | the old connection ends first, so the new client never sees its questions; a question asked between the two fails with `NotConnected` |

What was queued before the call of `ask()` or `send()` reaches the client
before the question, because the question goes on the same normal lane, at
once or later when its turn comes. Unlike a request answer, a change made
while a new connection is synchronized is no exception, as the question waits
for the end of the sync. A question that waits for its turn also follows the changes
made before it is sent.

| Change made before the question | Before the question? |
|---|---|
| `Value`, `Static`, `ValueTake`, `VecState`, `MapState` | yes |
| normal-lane `Data*` and `Image*` sets, fills, headers and unsplit updates | yes |
| `Image` update split with `max_lines` that does not wait | no, for the parts after the first |
| any `low_priority` state | no: its lane is sent only while the normal lane is idle |
| file transfer data | no: it has a channel of its own |
| work handed to another thread without waiting for it | no |

A question and an answer are values, at most 1 MiB each. The message of
`QueryFailed` is cut to 4096 bytes on a character boundary, like request
failures, by the client and again by the server, and so is the message of an
answer that does not decode. The text of a protocol error `ask()` returns or
raises adds the prefix `protocol error: ` to it.

The Python server never holds the lane lock while it takes the GIL. `ask()`,
`send()`, `is_busy()` and `cancel()` encode the question with the GIL, then
release it for every lane operation; `ask()` waits in slices of 100 ms and
takes the GIL between them only to check for signals, and decodes the answer
with the GIL after the wait. `KeyboardInterrupt`, or another exception a
signal handler raises, withdraws the question like a timeout and propagates;
Python delivers signals to the main thread only, so this applies to an
`ask()` there. The reader takes the lane lock without touching
Python. No thread can therefore hold one of the two while it waits for the
other.

## Transfers and acknowledgements

Large numeric buffers, image sets, image updates and collection replacements
are split into chunks of 512 KiB and published to a client handle only after
the last chunk arrives. Small messages queued together are merged into one
frame of up to 256 messages and about 512 KiB, which saves a socket write per
message. A message larger than 64 KiB, such as a full chunk, is sent as a frame
of its own: the WebSocket library moves the unsent rest of a message after
every partial socket write, so large frames cost time quadratic in their size.
Acknowledgements provide backpressure and release pending server work.

`Data`, `DataMulti`, `Image`, `ImageMulti`, `DataTake` and `DataMultiTake`
send one acknowledged transfer at a time, and the multi states one per key: the client
acknowledges each key on its own (`AckKey`), and the keys do not wait for each
other. A change waits until the client has acknowledged the previous one of
its key, then queues its transfer and returns, so the changes one thread makes
to these states and to any other state reach the client in the order they
were made, unless the state has [low send priority](#send-priority). Changes
that different threads make to different keys can overtake each other.
With `wait`, a change returns only once the client has acknowledged it, or
the connection has ended; the call does not tell the two apart.
`is_idle` tells whether nothing is in flight, so a producer can skip a frame
on a slow link instead of waiting. A change made while no client is
synchronized is only stored, and none of these calls waits then.

When a client connects, every state is synchronized from the server's current
contents; a change made while the client was away is not replayed. A
`DataMulti`, `DataMultiTake` or `ImageMulti` is reset first and then receives
its keys one by one, so for a moment a reconnected client shows the collection
empty or with only some keys, until the last key has arrived. A partial transfer from a lost
connection is dropped on both sides.

A whole-collection replacement of a `VecState` or `MapState` larger than one
message is split at item boundaries and applied on the client only after its
last part arrives. These parts need no acknowledgement. Every other change of
a collection sends one item: a `VecState` sets, appends, inserts or removes
the item at an index, which the client applies in the same order, and a
`MapState` sets or removes one key.

An image update is applied on the client once, like a set, unless `max_lines`
splits its rectangle into parts of at most that many rows from the top. Each
part is a complete update, chunked like any other, applied and acknowledged on
its own, and the client repaints after every part. The call queues the
first part and returns; each further part is sent once the client has
acknowledged the one before. A split update is therefore the one exception to
the order above: later changes of other states can reach the client before its
remaining parts, and the next change of the image waits until its last part
has been acknowledged.

Parts that are not sent yet can be dropped, and what is in flight never is. A
set drops them, because it overwrites the whole image. A forced update drops
them when its rectangle covers the rectangle of the whole split update;
otherwise it waits like any other. Either way the call still waits for the part
in flight, and the client ends with the server's pixels, because what is
dropped is overwritten.

Each key of an `ImageMulti` has its own transfer, and a set or a forced update
drops only waiting parts of its own key. A remove drops the waiting parts of
its key and is queued once nothing of that key is in flight. A reset drops the
waiting parts of every key and is queued once nothing of any key is in flight;
it first waits for the producers of every key, so none sends an image the
reset would leave on the client only. Neither needs an acknowledgement. A
disconnect invalidates pending work with a transfer generation, and reconnect
synchronization resets the client collection before sending the server's
current keys. A key's next change waits until the client has acknowledged its
synchronized image; keys the synchronization did not send are free at once.

Waiting for acknowledgements slows the server down to the client's pace. A
client that disappears without closing the connection would make it wait
forever, so the server pings the client every quarter of the heartbeat timeout
and treats a client that sent no frame (an acknowledgement, a value, or the
automatic pong) for the timeout as disconnected. The connection is then closed,
also when a send is waiting for socket buffer space, and pending work is
released as for any disconnect. Native clients answer pings on their network
task and browsers answer them outside the page, so a busy UI does not count as
silence. A client receiving a large message sends nothing until it arrives, so
the timeout must exceed the longest transfer over the slowest expected network.

The client watches the server the same way. Right after the transfer limits,
the server sends its timeout (`Heartbeat`); at every ping it also sends a
`KeepAlive` message if it sent the client nothing else since the previous ping.
A ping is not enough, because a browser answers it without showing it to the
page. A client that waits longer than the timeout for its next frame ends the
connection as `ConnectionLost`, and its send task gets one second to finish
before it is dropped, so a write to a dead connection cannot hold up the next
attempt. Without the heartbeat the server sends neither message and the client
waits indefinitely.

A numeric take (`DataTake`, `DataMultiTake`) is acknowledged when it arrives,
so a fast producer on a slow link waits for the client instead of queuing
transfers the UI never sees; a new one replaces a buffer the UI has not taken.
With `blocking = true` the client acknowledges the transfer only when the UI
calls `take`, so the next send waits until then. A remove or reset of a
`DataMultiTake` key does not wait: the client acknowledges the blocking value
it drops. A `ValueTake` is not acknowledged unless it is blocking, which works
the same way. For numeric takes, `cache = true` also retains the last transfer
for synchronization with a newly connected client. Values the client had not
taken stay takeable while it is disconnected, and are dropped once a new
connection is accepted, before the synchronization: a reconnected client holds
only the cached values.

## Send priority

A bulk state (an `Image`, `ImageMulti`, `Data`, `DataMulti`, `DataTake` or
`DataMultiTake`) can be created with low send priority: `#[state(low_priority)]`
on its field, on a substate for every bulk state inside it at any depth, or
`StatesCreator::low_priority` in a hand-written `State`. The generated server
bindings pass the priority to the state's constructor; the client behaves the
same either way, and the priority is not part of the layout hash.

The server sends the messages of these states in a lane of their own, only
while no message of a normal-priority state waits. Every message of such a
state uses the lane, so the state keeps its own order. A change of another
state made after it can reach the client first, though: after
`image.set(frame); label.set(text)` the client may show the new label before
the new frame. Where that order matters, `wait` on the bulk change keeps it.
The same holds for everything else the server sends in the normal lane, such
as a file transfer offer: it can arrive before a low-priority change made
earlier, also before the first value of a low-priority state on a new
connection. The client repaints when the low-priority changes arrive, like
after any other change, and an explicit repaint request (`server.update`) is
sent in each lane, so it also follows the low-priority changes made before it.

The lane has a window, the file transfer window of the server's profile. The
server follows every frame of the lane with a small mark, which the client
answers once it has handled everything before it, and sends while the bytes
of unanswered frames are below the window. A normal message therefore waits
behind at most one window or one 512 KiB chunk of bulk data, whichever is
larger. The window also caps the lane's throughput, at one window or one chunk
per round trip: with the default profile, 512 KiB per round trip, which is
about 5 MiB/s over a 100 ms round trip whatever the bandwidth. The
`Throughput` profile doubles that, at the cost of twice the wait for a normal
message. In the latency benchmark, a value round trip during continuous 16 MiB
`Data` sets takes 2.5 ms instead of 133 ms over a 1 Gbit/s link and 50 ms
instead of 1350 ms over a 100 Mbit/s link, while the sets move 2 % and 11 %
slower; on loopback the sets move about a quarter slower.

After eight frames of normal messages in a row, the server first sends one
waiting frame of the low-priority lane or one chunk of file data, taking turns
between the two, so a busy normal lane slows the other lanes down but never
stops them.

## Passive clients

The active client has the seat: the session of the run loop, its message
queue, its scheduler and its acknowledgements. Passive clients have none of
that. The server keeps them in a registry, the `Hub` of
`server_core/passive`, which exists only when `max_passive_clients` is above
0, and every passive connection is served by a thread of its own
(`StatesPassive`) with a current-thread runtime. The socket was accepted on
the server's runtime; reading and writing it from another runtime works,
because the socket is registered with the server's I/O driver, which keeps
running. When the server stops, it closes every passive client before its
runtime goes, and the stop returns only once every passive thread has ended.

The design this follows, with its reasons, and the plan it was built in are
[multi-client.md](multi-client.md) and
[multi-client-plan.md](multi-client-plan.md); the feature is implemented on
branch `feat/multi-client`, and both documents stay until it is merged.

What a passive client still has to receive is an entry per state. Every
producer marks the entries of every passive connection through its state's
`Mirror`, under the storage lock right after storing its change, and wakes
the passive threads whose connection had nothing pending. Without a
registry the marks do nothing. Each entry also keeps in an atomic whether it
waits for a snapshot; that flag only changes under the state's storage lock,
so a mark that would change nothing on such an entry (an update, a flag)
reads the atomic and skips the entry's lock.

- **Encoded once.** A producer that sees a passive connection registered
  encodes its change once, before it takes any lock, and freezes it into
  `Bytes` that the active client's queue and every entry share. The active
  client gets the same bytes (`SenderData::Shared`), and no copy is made per
  viewer. Without a passive connection nothing is shared, so the active
  path builds its messages as before. A producer that did not encode, also
  one that checked just before a viewer joined, passes nothing, and the
  entry asks for a snapshot instead.
- **Whole states.** A set of a `Data` or an image gives the entry a *base*,
  the set's encoding, which replaces whatever the entry held; an add, a
  replace, a removal of elements, an image update or a header change is
  queued after it. A set that keeps the stored header does not describe the
  content on its own and asks for a snapshot, as does a forced image update
  without a header. Clears and resets ask for a snapshot, which is as small
  as their message. A split image update is one queued change for a viewer,
  all its parts back to back, while the active client still gets one part
  per acknowledgement.
- **Values and statics.** A set, and an edit of the active client that the
  server stores, asks for a snapshot. The viewer's thread clones the value
  under its lock and encodes it after releasing it, so the producer's next
  set waits for no encoding; a shared message per set was measured to cost
  the active client more.
- **Collections.** A change of one item of a `VecState` or `MapState` (a
  set, an append, an insert, a removal) is encoded under the collection's
  lock, where its index is known, as the active client's message always
  was. The active client keeps that message, as without viewers: a shared
  message would cost its writer a copy when it merges small messages into a
  frame. The viewers get one copy, made only when an entry would queue it,
  and an entry queues at most four item changes before it asks for a
  snapshot, which merges the rest of a burst; until the viewer took that
  snapshot, further changes cost the producer nothing for it. A whole `set`
  asks for a snapshot. A snapshot clones the items under the collection's
  lock and is encoded after it.
- **Keyed states** (`DataMulti`, `ImageMulti`) keep the same per key. A
  reset of the state asks for a reset and every present key, sent one key
  per turn, so a viewer never holds the whole collection at once.
- **Limits.** A queue gives way to a snapshot when it holds more than 32
  updates (4 item changes of a collection), when its updates reach the
  state's size, or when a pending base
  is more than twice the state's size because the state shrank; each limit
  counts the state as at least 64 KiB, so small states keep queueing. A
  keyed entry gives way to a reset and every key when it tracks clearly
  more keys than the state has, or when its keys together hold too much. A
  viewer that keeps up drains its queue every turn; one that reads slowly
  costs at most a few times the state's size per state, plus a small record
  per key of a keyed state, and skips to the newest content instead of
  falling behind.
- **Takes** (`ValueTake`, `DataTake`, `DataMultiTake`) reach viewers in
  rounds: a round starts with the cache (nothing for a `ValueTake`, the
  cached take, or a reset and the cached keys one per turn) and continues
  with every take, removal and reset applied after it, in order. The queue
  keeps the newest 16 takes and at most 64 MiB of them (always the newest
  one), and up to 4096 removals and resets; beyond that a new round starts.
  A take is marked for the viewers when it is stored, which is not always
  before the active client acknowledged the take before it. A `ValueTake`
  or `DataTake` set marks before it waits for the active client, but it
  first waits for the set before it: while one take waits for its
  acknowledgement and a second for its turn, a third is marked only once
  the second goes out. A `DataMultiTake` set stores and marks its take only
  after the wait for its key. A blocking `ValueTake` set does not wait for
  the viewer.

The order of a viewer's changes is the storage's: a producer marks under
the storage lock, and producers of one key are serialized by that key's
scheduler lock, which encoding before the lock does not change.
Changes of different keys can overtake each other, for viewers as for the
active client.

The lock order is the state's storage lock, then the registry, then the
entry; a passive thread never holds an entry or the registry while it takes a
storage lock, and passive code takes no lock of the scheduler, so a passive
client never waits for the active client's acknowledgements. Debug builds
assert that no entry is held when a storage lock is taken. Every snapshot,
the cache of a take state's new round included, is built with the entry
released. The other way round, a viewer makes a producer wait only while
it copies a snapshot under the state's storage lock, when it joins or falls
back to a snapshot. For a `Data`, an `Image`, one key of a keyed state or a
cached take that copy is as large as the content, so a producer of that
state, and through it the active client, waits for one such copy. A
passive thread tries a storage lock for 1 ms; when it is not free, the unit
stays owed, the turn goes on with the other states, and the
thread tries again after 5 ms. A read callback can hold the storage for
long, with a producer queued behind it and the thread behind the producer;
meanwhile the thread still reads its socket, so a viewer that leaves frees
its slot, it still sends its pings, and a stop of the server, which joins the
thread, does not wait for the callback.

A passive thread sends one frame per turn of its loop and checks before every
frame whether it should stop and whether a ping is due, so a long snapshot
does not starve the heartbeat. A turn holds every pending small state, one
unit of the bulk states (a base and its queued updates, a snapshot, one key
of a keyed state, or one take with the removals before it, with
low-priority states taking a turn when they have waited too long), and a
pending repaint. While data waits, a ping waits for one frame after the
previous ping, so a viewer whose link lets through little still gets its
states. After a turn that sent something, the next turn starts at once when
work is already there: a change arrived during the send, or a keyed or bulk
state has more units. Otherwise the thread does not wait for a wake-up: it
waits 2 ms (`LINGER`), raced against the stop request and the ping as every
other wait of the loop, and then looks at its dirty bits. Producers that
mark it meanwhile find no waiter and pay for no wake-up, and the changes of
those 2 ms go out in one turn. Only a turn without work sends the thread
back to waiting for the wake-up, so the first change after a quiet time goes
out at once. A pause before every turn would slow a keyed snapshot to one
key per 2 ms; so there is no fixed rate: a viewer that keeps up gets a state
as often as its turns go out, and a change at most about 2 ms after it was
made plus the time of the turn before. Takes are queued, not merged. The
frames follow the rules of the active
connection's writer. A stop between two frames sends the close frame and
drops the connection if the frame has not gone out within a second; a stop
while a frame is being written drops the connection at once, without a close
frame, because closing would first flush the partial frame onto the same
full socket. Either way a viewer that does not read cannot hold up
`disconnect_client` or `stop`.
`on_connect` of a passive client is queued once its thread is admitted, and
`on_disconnect` by a guard the thread drops when it ends, also when it
panics; a thread that never started queues neither. The callback workers
deliver the connect and disconnect events of all clients as one stream, one
at a time in the order they were queued, so a client's `on_disconnect` never
runs before or alongside its `on_connect`. The guard queues `on_disconnect`
while it holds the registry's write lock, in the step that removes the
connection, and the run loop needs that lock to admit a passive client: a
viewer admitted into the room another one left is announced after that one's
`on_disconnect`, so the callbacks never show more viewers than the limit
allows. The run loop keeps only each
thread's handle and its end event, so what a viewer that left was still owed
is freed when its thread ends.

What a passive client sends is read only for its error reports, which reach
`on_client_message`, as the active client's do: one callback, or one
warning without a callback, per report. At most 16 reports of one viewer,
and 256 KiB of them, wait in the callback queue for the callback or, without
one, for the log consumer, and at most 64 reports, and 1 MiB, of all viewers
together, the hub's budget: a waiting report outlives its connection, so
viewers that reconnect do not each bring a fresh budget. A report must fit
both; one beyond them is dropped, the first of a connection with a warning,
and the number dropped is logged when the connection ends. A viewer that
reports faster than the callback runs can neither grow the server's memory
nor hold up the active client's callbacks. A waiting report keeps a
copy of its own bytes, not the frame it came in. Anything else is dropped: the first
of each kind is logged as a warning naming the client; the rest are only
counted, and their number is logged once, when the connection ends, so a
client that sends millions of them in one frame cannot flood the log or the
queue of a log consumer. The connection stays open. The client already
sends nothing else on a passive connection, so this only catches a client
that misbehaves.

None of this touches the active path. The active session writes as before,
its serializer loop has no check per message, and "server wins" of
concurrent `Value` writes is unchanged: it decides between the server and
the active client, the only client that writes, and a passive client's
writes never reach a state. A passive connection that ends resets nothing of
the active client's: no signals, no transfers, no pending acknowledgements.

## File transfers

`Download<M>` and `Upload<M>` move files and buffers that are not state. They
share the WebSocket with the state messages but not its queue.

**Lanes.** The server's writer sends a heartbeat ping (with its keep-alive
message, when due) first; each peer's writer then sends any queued
state message, and a chunk of file data only when no state message waits. On
the server, the low-priority lane of [send priority](#send-priority) goes
between the two, and the starvation guard described there also lets file data
through a busy state lane. The control frames of a transfer (offer, accept, credit,
cancel, finished) travel with the state messages and keep their order, so a
state change the server sends after a finished transfer arrives after the
client sees it done.

**Credit.** The receiver grants a window of credit and returns it chunk by
chunk as its sink takes the data. The sender never has more than one window
between the two applications, wherever the bytes sit: its socket buffer, the
network or the receiver's queue. A state message therefore waits behind at
most about `window / link rate` of file data, about 2 ms at 1 Gbit/s with the
default window, and a slow disk on the receiver slows the sender instead of
filling memory. The window also caps throughput at about one window per round
trip, which matters only over long round trips.

**Profiles.** The window and the chunk size come from the server's transfer
profile, which the server announces right after the granted role, before any
transfer frame, so both peers use the same:

| Profile | Window | Chunk | For |
| --- | --- | --- | --- |
| `Responsive` | 64 KiB | 16 KiB | slow links, where the UI must stay responsive |
| `Balanced` (default) | 256 KiB | 32 KiB | links from 100 Mbit/s up |
| `Throughput` | 1 MiB | 128 KiB | a client on the same machine, or bulk transfers |

A smaller chunk returns credit in smaller steps, which keeps the flow steady
on slow links; a larger one costs less per chunk on fast ones.

**Offers.** Nothing flows until the receiver accepts, and the receiver
chooses the destination; a name from the sender is only a hint. The names of
the files and of the transfer are checked when an offer arrives (relative, `/`
between folders, no `.` or `..`, at most 4096 bytes), and the names of the
files, before any data flows, against the receiver's system (Windows reserved
names and characters, names that differ only in letter case). No file is
saved outside the folder the receiver chose. The folder is opened once, every
folder below it is reached by its name from the open folder above it, and a
file is created and renamed by its name in its open folder, never by a path.
A symbolic link among the folders fails the transfer: one that is there when
the first data arrives, before a file is written; one put there while the
transfer runs, at the file it is in the way of. Each
file is written to a temporary file and renamed over its target when
complete, with the sender's modification time; the rename replaces what was
there, a link included. When a transfer fails, the partial file is removed
and complete files of the set stay.

**One at a time.** An endpoint carries at most one unfinished transfer: a
second send on the server fails with `Busy` or, with `wait`, waits, and
waiting senders are served in call order; on the client it returns `false`
and changes nothing. Endpoints are independent, but only one
transfer per direction sends data at a time, so a transfer accepted on a
second endpoint stays pending until the first finishes. A server endpoint
without a receiver rejects uploads, and the client sees `NoReceiver`; a
receiver that fails before it answers is reported to the client as
`Receiver`, with its message. The `Reject` frame carries which of the three
it is, so a client tells a refusal on purpose from a server-side failure.

**Client endpoints.** On the client, `Upload` and `Download` are the
transfer, as a `Request` is the request: there is no handle. Each client
endpoint has a view that the engine updates in the same critical section as
the endpoint, and a transfer forwards each status change to it while its own
lock is held, so the view follows a transfer's changes in their order even
when they come from several threads (the pump, a picker). The status kind is
one atomic read; the view's lock is the last one taken (engine, then
transfer, then view), so reading a status, the progress or the name never
takes the engine's lock. The view shows the latest send or offer: `Idle`
when nothing is shown, `Offered` for an offer not answered yet, then
`Pending`, `Running`, `Done` or `Failed`. A cancel, a rejection, a withdrawn
offer and a closed picker go back to `Idle` at once, and a late status of the
transfer they left is ignored. The data of a memory download stays on the
endpoint until it is taken, cleared, or dropped by the next accept that
starts a transfer. The engine drops it in the same critical section that
starts that transfer, so a new offer, and an accept that starts none (the
offer is gone, the sink refuses it, a picker is closed or answers an offer
that is gone), leave it.

A `Download` answers an offer by its key: every transfer of an engine has a
key that is never used again, and `read_offer` remembers the key of the offer
it showed. An accept or a rejection takes the right to answer only while that
offer still waits unanswered, so one for an offer withdrawn, replaced or
answered already does nothing.

**Disconnects.** A transfer belongs to one connection. A disconnect fails every
transfer on both sides as disconnected, and nothing is resumed after a
reconnect. An offer the client has not answered yet is no transfer of the
client: its `Download` goes back to `Idle`, also while a destination is being
picked. A client process that exits during a transfer can leave a
temporary `.part` file behind.

**Browsers.** A page cannot write to disk, and the browser's file APIs need
HTTPS or `localhost`. A browser client therefore accepts a download as browser
downloads: the server sends a one-time ticket over the WebSocket, and the
browser fetches `/egui-states/transfer/<ticket>` from the server's port over
HTTP, or HTTPS when the server uses TLS, one download per file (folders flattened into the name) or one
uncompressed zip of all files. The zip holds each modification time twice:
exactly, in the extended timestamp that most unzip tools read, and as UTC in
the classic fields, which have no time zone and which other tools show as
local time. The ticket is the only access control, so it is
random, works once and expires after 30 seconds. Progress is the server's view
of the bytes it has sent. These downloads run on their own TCP connection,
outside the credit window, so they share the link with the state messages
like any other download. A development server that serves the page must
forward this path too; the showcase's `Trunk.toml` shows how. Browser uploads
read `File` objects in slices and travel in the lane like native ones.

## Data and image headers

A `Data`, `DataMulti`, `DataTake` or `DataMultiTake` can carry a typed header
next to its buffer: any `Typed` value up to the size of a value (1 MB), for
example the shape, the axis scale or the units of the numbers. The header type
is part of the state type, `Data<f32, Meta>`; `Data<f32>` has no header. An
`Image` or `ImageMulti` can carry one next to its pixels in the same way,
`Image<Meta>`, for example a frame number or the pixel size; every key of an
`ImageMulti` has its own. Images follow the rules for `Data` below, with the
differences listed at the end.

A state with a header type never holds data without a header. The set that
creates the data of a `Data` or a `DataMulti` key must carry one, and so must
every take; without it the call fails. The header
type therefore needs no default, and the client never invents a header.

A change can carry a new header, which the client publishes together with the
buffer, also when the transfer is split into chunks: readers never see a new
header with an old buffer. To read the two together, use a `*_with_header`
getter: separate reads of the buffer and the header can each
see a different change. A change without a header keeps the current one.
Clearing a buffer keeps its header unless a new one is given; resetting a
`Data`, removing a `DataMulti` key or resetting the collection drops the
headers with the data. A header can also be sent alone, for data that is set.
Unlike a buffer change, the client does not acknowledge it, so a header sent
alone does not wait for the client itself, as with values. It keeps its place
after the buffer changes of its state, though: while another thread's change
to the state, or to the same key of a `DataMulti`, waits for the client's
acknowledgement, the header waits behind it.

A header that the client cannot accept, because it has the wrong type, is too
large or does not decode, fails its message like invalid data does: the client
acknowledges it, reports the error and keeps its buffer and header. For an
`Add` or `Replace`, the dropped change leaves the client behind until the next
complete set or reconnect.

For images:

- The set or fill that creates an image, or a key of an `ImageMulti`, must
  carry a header.
- An update can carry a new header. When `max_lines` splits it into parts, the
  header goes with the first part, and the client shows it together with that
  part; the later parts keep it. A scan sent line by line, one update per
  line, passes the header only with the first line of a new frame.
- A set, a fill and a forced update always send the stored header again. They
  can drop the waiting parts of an earlier update, and one of those may have
  carried a new header.
- A header sent alone waits until the transfers of its image or key are
  acknowledged, including the waiting parts of a split update, so it never
  overtakes the pixels sent before it.
- The client stores the header with the texture, but egui uploads a texture
  change at the end of the frame being drawn. For that one frame the UI can
  show the old pixels next to a new header, or the new pixels next to a header
  read before they arrived. Every change requests a repaint, so the next frame
  shows them together.
- A placeholder from `Image::initialize` has no header until the server sends
  an image; `Image::initialize_with_header` gives it one. Neither replaces an
  image or header from the server.

## Enums with data

`#[egui_states::typed]` accepts an enum whose variants carry data, alongside
fieldless enums. A typical use is commands with parameters: one
`#[state(queue)] Signal<Command>` delivers every command, in order, to one
callback, whereas separate signals can run their callbacks at the same time on
different workers. An enum with data can be used wherever a typed value can:
in values, statics, signals, takes, collections, data and image headers and
transfer metadata, and inside structs and other enums.

```rust
#[egui_states::typed]
#[derive(Clone, egui_states::InitialValue)]
pub enum Command {
    Stop,                      // unit variant
    MoveTo { x: f32, y: f32 }, // named fields
    SetGain(f32),              // tuple variant
    Mark(u32, String),
}
```

- **Wire.** Postcard sends the variant's position, then its fields in order,
  so the protocol is unchanged. Fieldless enums keep their encoding and type
  hash: the macro describes an enum as `ObjectType::DataEnum` only when a
  variant has fields. The type hash covers the variant names and kinds and the
  field types, not the field names, as for structs.
- **Not supported**, as compile errors: explicit discriminants (the wire never
  carries them), empty `Variant {}` or `Variant()` variants (write `Variant`),
  generics, an enum without variants, and a field that contains the enum
  itself. `#[derive(Atomic)]` supports only fieldless enums; an enum with data
  that fits in 64 bits can implement `Atomic` by hand.
- **Initial values.** With `#[derive(InitialValue)]`, `#[state(init = ...)]`
  can start a `Value` or `Static` from any variant, which both generators
  emit.

In Python, a fieldless enum stays an `IntEnum`. An enum with data is a class
that only holds its variants: each variant is a frozen dataclass nested in it,
and `Command.Type` is the union of them, the type of a value.

```python
def on_command(command: Command.Type) -> None:
    match command:
        case Command.Stop():
            ...
        case Command.MoveTo(x=x, y=y):
            ...
        case Command.SetGain(gain) if gain > 2:
            ...
        case Command.SetGain() | Command.Mark():
            ...
        case _:
            assert_never(command)
```

- All three kinds of variant are created by a call: `Command.Stop()`,
  `Command.MoveTo(x=1.0, y=2.0)`, `Command.Mark(1, "a")`. Two values are equal
  when they are the same variant with equal fields, so a unit variant is
  compared with `==`, not `is`.
- A unit variant needs its parentheses in a `case` too. `case Command.Stop:`
  compares the value with the class and never matches. Passing the class as a
  value, `set(Command.Stop)`, raises a `TypeError` that names the fix.
- A variant with named fields has them as attributes, `c.x`. A tuple variant
  is read by position in a `case`; it is not a `tuple`, so it has no length
  and no index.
- Because the type is a union, a type checker knows every variant: with
  `typing.assert_never` in the last `case`, it reports a `match` that misses
  one, as the Rust compiler does. `Command` itself is not the type of a value
  and has no values, so `isinstance(c, Command)` does not hold; test a variant,
  `isinstance(c, Command.MoveTo)`.
- A variant does not check the types of its fields when it is created, as a
  generated struct does not. A type checker reports `Command.SetGain("text")`;
  at run time the server rejects it when the value is set and keeps the old
  value. The error names the field:
  `Command.SetGain._0: must be real number, not str`. Inside other values the
  path continues, as in `HandledCommand.command.Load.summary.level` or
  `[1].SetGain._0` for an item of a list.

A value can be a dict key when its fields are hashable, which a struct is not.
A variant or field name that is a Python keyword gets an underscore
(`Command.None_`, `from_`), and so does a variant called `Type`, which makes
way for the union. A raw identifier loses its `r#` in Python (`r#type` is
`type`). A struct, an enum or a state group has no such spelling, because its
name is not on the wire: one named like a Python keyword (`None`, `lambda`)
is an error when the Python bindings are generated, and a plain name in the
Rust bindings.

The generated modules refer to what they import through private aliases and
full paths, so a state group may share a name with it: `Sequence` or
`ClientPolicy` in Python, `Option` or `Send` in Rust. A state group cannot be
named `StatesServer`, `enums`, `structs` or `s`, and in Python also not `np`
or one of the aliases, which start with an underscore (`_Sequence`,
`_CallbackError`).

## Repaints and runtimes

The client repaints after every change the server makes; server setters
have no repaint argument. The server merges its messages into WebSocket
frames, and the client repaints once per frame that changed a state, after
applying all of the frame's messages, so changes made one after another
usually reach the UI in one repaint. Only the first and middle parts of a
split transfer, which the client buffers, do not repaint. A change made after
slow work, such as reading hardware between two sets, travels in a frame of
its own and repaints again; the client also repaints for its own reasons,
such as user input, so a sequence of changes is never guaranteed to appear in
one repaint. Changes that must appear together belong in one state.

`server.update` asks the client to repaint without changing a state, at once or
after a delay expressed in seconds.

Native clients and servers each own a background thread and Tokio runtime.
WASM clients run their synchronization future on the browser executor.

## Numeric and image data

`Data` transports contiguous primitive numeric buffers (`u8` through `u64`,
`i8` through `i64`, `f32`, and `f64`) in native-endian representation, with an
optional typed header (see [Data and image headers](#data-and-image-headers)). This is
an efficient same-architecture transport; callers should not treat its raw byte
form as a portable file format.

A `Data` starts "not set", like a missing `DataMulti` key: its getters return
`None` on both sides until a set creates the data, so an
empty buffer differs from no data. Only a set creates the data; every other
change of data that is not set fails, and a reset returns the data to "not
set". A client keeps its last data across a disconnect, and the
synchronization of the next connection replaces it with the server's data, or
returns it to "not set".

Server image shapes use `[height, width]`, origins use `[y, x]`, and public
server inputs may be gray, gray-alpha, RGB, or RGBA. Client textures expose
egui's `[width, height]` size convention.

The server stores an image in the format of its last set, or of the color of
its last fill, so a gray image takes one byte per pixel; `get` returns it in
that format, and an image that was never set has none. An update with fewer
channels is converted while it is written. An update with channels the image
lacks first widens the whole image to the smallest format that holds both:
gray gains equal color channels and a missing alpha becomes 255, so gray-alpha
and RGB meet at RGBA. Only a set or fill narrows it again. Every message
carries its own format, and the client expands each to its RGBA texture, so
the reconnect synchronization sends the stored format too and the client ends
with the same pixels either way.

The client creates each texture in the egui context passed to
`ClientBuilder::new` when the first complete image for it arrives, so an image
sent right after connecting is never lost. Until then the client handles
report no texture, unless `Image::initialize` set a placeholder. A placeholder
is only created while no texture exists, so it never replaces a server image.

A client keeps an `Image` across a disconnect, and the synchronization of the
next connection replaces it with the server's image. A server that has none,
such as one that was restarted and has not set the image yet, says so in the
synchronization, and the client returns to no texture, or to the placeholder
it showed, in the same texture. The keys of an `ImageMulti` are reset by
every synchronization.

Every image dimension is limited to **65,536 pixels, inclusive**, for both `Image`
and each entry in `ImageMulti`. Rust and Python inputs, server storage and
transport packers, and client receive paths enforce the same limit before
allocating image storage or applying changes. Partial updates must also end
within that boundary and the existing image. The wire format retains `u32`
dimensions because 65,536 does not fit in `u16`.

Renderer and available-memory limits can be smaller than the library limit;
the per-side cap does not guarantee that a 65,536-square image can be
allocated or displayed.
