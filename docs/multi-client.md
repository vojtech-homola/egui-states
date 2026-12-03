# Multiple clients (design)

**Status: implemented on branch `feat/multi-client`, not yet merged.** This
document records what was agreed for a server that serves more than one
client. [multi-client-plan.md](multi-client-plan.md) says how the code
changes and in which order. The behaviour is described for users in the
README ("Clients and viewers") and for maintainers in
[architecture.md](architecture.md) ("Passive clients"); this document and the
plan stay for the review of the branch and are deleted when it lands.

## Goals

- **Single-client mode stays what it is today**, in behaviour and in speed and
  latency.
- **Multi-client mode has one active client and several passive ones.** The
  active client does everything a client does today. A passive client only
  watches.
- **The active client sees exactly what a single client sees.** Its
  acknowledgements pace the server as today.
- **A slow passive client slows nobody**, neither the active client nor other
  passive clients. The active client may slow passive clients, because it
  already paces the server. A passive client makes a producer wait only
  while it copies a snapshot under the state's lock, when it joins or falls
  back to a snapshot. For a `Data`, an `Image`, one key of a keyed state or
  a cached take that copy is as large as the content, so a producer of that
  state, and through it the active client, waits for one such copy.
- **A passive client ends on the server's current state.** It sees every
  change when its link is fast enough and the newest state otherwise.
- **Expected use:** a small number of clients on fairly fast links.

## Mode

One server setting selects the mode: `max_passive_clients`. With `0`, the
default, the server is in single-client mode and behaves as today. Any larger
value turns multi-client mode on and is the number of passive clients the
server admits.

## Roles and admission

A connection has one role, **active** or **passive**, for as long as it lives.
To change role a client disconnects and connects again.

**The client asks, the server decides.** The handshake carries the role the
client wants.

- A client that asks for **passive** becomes passive. When
  `max_passive_clients` passive clients are connected, it is refused with
  close code 4008, which the client reports as `CloseReason::Full`. In
  single-client mode every passive request is refused this way.
- A client that asks for **active** gets the seat when it is free. When it is
  taken, `ClientPolicy` decides:

| Policy | The new client |
|---|---|
| `Replace` (default) | takes over the seat; the connected client is closed with 4005 |
| `Reject` | is refused with 4003 (`Busy`) |
| `Passive` | joins as passive, or is refused with 4008 when the passive limit is reached |

`ClientPolicy.Passive` needs `max_passive_clients > 0`; the server refuses to
be created otherwise.

**The server tells the client its role.** A client that asked for active can
end up passive, so the server sends the granted role on every connection,
before the synchronization, in single-client mode too.

**Connect requests.** A registered connect-request callback is asked for
every client, passive ones included, and sees the role the client asked for
and its description. It decides instead of the policy, as today, and its
answer stays a `bool`: accepted in the role asked for, or refused.

**The seat can be empty.** Passive clients may connect before any active
client and stay when it leaves. The server then behaves towards the seat as
it does today without a client: a set stores its value and waits for nobody,
`Query.ask` returns `NotConnected`, a `Download` fails. Passive clients still
receive the states.

**One token.** A configured token is required from every connection. Passive
is a convenience, not a permission: whoever may connect as a viewer may also
ask for the active role.

**Description.** A client can give a short description of itself, set once on
`ClientBuilder`. It is at most 128 bytes; a longer one is not cut: the client
reports it before it connects, and the server refuses one that arrives
anyway. It is a label for logs and for whoever decides a connect request, not
an identity.

## What a passive client receives

| State kind | Passive client |
|---|---|
| `Static`, `VecState`, `MapState`, `Data`, `DataMulti`, `Image`, `ImageMulti` | everything the server holds |
| `Value`, `ValueAtomic` | the server's sets and the active client's edits; it cannot change the value |
| `Signal` | nothing; it cannot emit |
| `ValueTake`, `DataTake`, `DataMultiTake` | delivered, see below |
| `Query` | nothing; the question is shown to the active client only |
| `Request` | nothing; it cannot send |
| `Download`, `Upload` | nothing; transfers belong to the active client |
| `server.update` (repaint) | yes |

**Takes** are events, not state. They reach passive clients too, but a
`blocking` take waits only for the active client, and a passive client that
falls behind loses the oldest takes that wait for it. A passive client that
joins receives only cached numeric takes (`cache = true`), as a new client
does today. A passive client that fell behind loses the oldest takes; it
starts again from the cached takes, as one that joins, only after 4096
waiting removals and resets, or after a cached take, a removal or a reset
that was not encoded for it.

## A passive client in the UI

The client code is the same for both roles, and one application can be
either: the UI chooses the role when it connects.

```rust
client.connect();                    // asks for the active role, as today
client.connect_as(Role::Passive);
client.role() -> Role                // granted role; before a grant, the one asked for
```

An automatic reconnect asks for the role of the last connect call. After a
disconnect `role()` keeps the last granted role, so a passive client does not
write locally while it is away. A refusal as `Full` is retried with a wait,
like `Busy`. `disconnect()` ends the attempt or connection running when it
is called, also one still connecting or waiting for approval and also when
`connect_as` follows at once: the next attempt then asks for the new role.
A `connect_as` while an attempt or connection runs that no `disconnect`
ended changes nothing, neither the role nor the next attempt; it decides
this under the lock that orders it against `disconnect` and against the
begin and end of an attempt, so a call racing either is one of the two
orders, never a mix.
A write checks the role where it is ordered against the server's values, so
a write racing the passive grant changes nothing either.

On a passive client a write changes nothing locally and sends nothing. A
stored local value the server never received would otherwise stay on the
viewer's screen with nothing to correct it.

| Handle | On a passive client |
|---|---|
| `Value::set`, `set_signal` | no effect |
| `Value::edit`, `write`, `Diff` | the closure runs on a copy and the change is dropped, so a dragged slider snaps back |
| `Signal::emit` | dropped |
| `Request::send` | returns `true`; the status becomes `Failed(Passive)` |
| `Upload::send_*` | fails with `Passive`; a `Download` never receives an offer |
| `Query` | `is_pending()` is always `false` |
| takes, every getter | work as on the active client |
| error reports to the server | still sent |

Dropped `Value` and `Signal` writes are silent on the client;
`Request::send` and `Upload::send_*` report the failure, as the table shows.
The server enforces the role by
itself: it drops a write that arrives on a passive connection and logs a
warning for the first one of each kind on a connection; the later ones are
counted and their number is logged once, when the connection ends. Disabling the widgets is the application's job, one check of
`client.role()` at the top of the UI; without it the widgets snap back.

## How passive clients are synchronized

The active client keeps today's path: one ordered queue, one writer, and
acknowledgements that pace the server. Passive clients are not copies of that
stream. Each passive connection tracks, per state, what it still has to
receive:

- **Needs full sync.** A flag. The passive client will get the state's
  current content, built when its turn comes, so it is always the newest and
  costs no memory while it waits.
- **Pending messages.** The messages the server already encoded for the
  change, shared with the active client: a whole set of a bulk state, and
  after it the last few partial updates, in order.

A change of a state updates the entry of every passive connection:

- A set of a small state (`Value`, `Static`, a whole `VecState` or
  `MapState`), and an edit of the active client the server stores, clears
  the entry and sets the flag. The thread only clones the content under the
  state's lock and encodes the snapshot after it, so a producer never waits
  for that encoding. (Sharing the encoded message, as bulk sets do, costs
  every set allocations and the active client's writer a copy, which the
  benchmarks showed to be dearer for these small, frequent changes.)
- A set of a bulk state (`Image`, `ImageMulti`, `Data`, `DataMulti`) replaces
  the entry with the set's encoded messages. The passive client then costs no
  copy of the state and no time under its lock; a newer set replaces a
  pending one.
- A partial update is appended to the queue.
- When the queue then holds more than a fixed number of updates, or their
  bytes reach the size of the full state, the entry is dropped and the flag
  is set. Beyond that size a full sync is cheaper than the queue. For the
  single-item changes of a `VecState` or `MapState` the number is small
  (four): their snapshot is cheap and merges a burst, so a burst falls back
  at once and a change now and then is still queued.
- A change that would leave a flagged entry as it is (an update, a flag)
  skips it without taking its lock, and a collection's item change is
  encoded for the passive clients only when one of their entries would
  queue it.

Both limits are built in; there is no parameter. States with partial updates
are `Image` and `ImageMulti` (updates), `Data` and `DataMulti` (add, replace,
remove), and `VecState` and `MapState` (single-item changes). `DataMulti` and
`ImageMulti` are tracked per key, so a change of one key resends no other
key. Takes use the same queue without the fallback: on overflow, by count or
by bytes, the oldest take is dropped and the newest is always kept.

What follows from this:

- **Joining needs nothing special.** A new passive client starts with every
  state flagged. The flag is also the fallback for a queue that overflowed
  and for a change whose messages cannot be shared.
- **Order within a state is exact.** The entry is updated under the state's
  own lock, the lock a full sync is taken under, so an update never lands
  before or twice around its snapshot.
- **Order across states is not kept.** A passive client can briefly show a new
  value of one state next to an old value of another. Each state ends on its
  final value.
- **Bursts merge.** Two changes made back to back can reach a passive client
  as one, also on a fast link.
- **Memory is bounded.** Per passive connection and state, at most about
  three times the size of the state: a pending set, the updates after it, and
  an older set that is still being written. For a keyed state the entry also
  keeps a small record per key, so a state with very many small keys costs
  more than that. The messages are shared between
  passive connections. The take queue is bounded by count and by bytes.
- **The client needs no new message.** A passive client applies the update
  and synchronization messages a client handles today. It sends no
  acknowledgements.

**One thread per passive connection.** The thread goes through its entries,
small states before bulk ones and in turn, so a state that changes constantly
cannot starve the others, and writes to its own socket. Passive work never
runs on the server runtime's two workers, which serve the active client.
After a turn that had work the thread starts the next turn at once when more
work is already there (a change arrived during the send, or a keyed or bulk
state has more units); otherwise it does not wait for a wake-up but looks
again 2 ms later, and only after a turn without work does it wait to be
woken. During a burst the producers then pay no wake-up per change, and the
changes of those 2 ms go out in one turn. There is no fixed rate: a pause
before every turn would slow a keyed snapshot to one key per 2 ms. A change
reaches a viewer that keeps up at most about 2 ms after it was made, plus
the turn before; in a burst it sees fewer intermediate values of a state sent
as a whole and still ends on the final one. Takes are queued, not merged. The
first change after a quiet time goes out at once.

**Encode once.** A bulk set, a partial update, a take or a take's removal
or reset is encoded into messages that the active client's queue and the
passive entries share, so a passive client costs no second copy and no extra time
under the state's lock. The message container on the active path therefore
becomes one that can also hold shared bytes; single-client mode never creates
shared ones, and the benchmarks must show it as neutral. With no active
client connected the server still encodes these changes when passive clients
are. The single-item changes of a `VecState` or `MapState` are the exception:
they are small and come in bursts, and a shared message costs the active
client's writer a copy when it merges small messages into a frame, so the
active client keeps its own message and the passive clients get one copy of
it, made only when one of them queues it.

**No rate cap** in the first version. A passive client that keeps up gets
each change of a state sent as a whole unless a newer one came before its
next turn; one that does not keep up skips by itself through the fallback.
A `Value`, a `Static` and a whole `VecState` or `MapState` set are not shared:
each viewer's thread encodes them from a snapshot.

## Server API

Python; Rust has the same shape in `ServerOptions` and `StateServer`.

```python
class Role(Enum):
    Active = 0
    Passive = 1

class ClientPolicy(Enum):
    Replace = 0     # a new active client takes over the seat
    Reject = 1      # the new one is refused as busy
    Passive = 2     # the new one joins as passive instead

class ClientInfo:            # read-only; equal infos are one connection of one server
    address: str             # "ip:port"
    role: Role               # the role the server granted
    description: str         # from the client, "" when it gave none

StateServer(
    ...,
    client_policy: ClientPolicy = ClientPolicy.Replace,
    max_passive_clients: int = 0,        # 0: single-client mode
)

server.is_connected() -> bool                   # the active client
server.clients() -> list[ClientInfo]            # the active client first
server.disconnect_client(client: ClientInfo | None = None) -> None   # None: the active client

server.on_connect(func: Callable[[ClientInfo], Any])
server.on_disconnect(func: Callable[[ClientInfo], Any])
server.on_connect_request(func: Callable[[ConnectRequest], bool])
# ConnectRequest: address, role (the one asked for), description, is_pending()
server.on_client_message(func: Callable[[ClientInfo, str], Any])
```

`on_connect` and `on_disconnect` run for every client and now take a
`ClientInfo`, which breaks existing callbacks. A handler that stops work when
the operator leaves must check `client.role`. `on_connect` runs for a passive
client when it is admitted, not when its first synchronization has been sent.
The connect and disconnect callbacks run one at a time, in the order the
clients came and went, also with several callback workers: a client's
`on_connect` has returned before its `on_disconnect` starts. A passive
client admitted into the room another one left is announced after that one's
`on_disconnect`, so the callbacks never show more passive clients than
`max_passive_clients`.
`on_client_message` also says which client sent the report. At most 16 reports
of one passive client (and 256 KiB of them) wait for the callback, or for the
log without one, and at most 64 reports (and 1 MiB) of all passive clients
together: a report outlives its connection, so viewers that reconnect share
this bound. The rest are dropped with one warning per connection and counted.

Two `ClientInfo`s are equal when they describe the same connection of the
same server: the identity is unique in the process, so the infos of two
servers never mix in a dict, and `disconnect_client` ignores an info of
another server.

Everything that waits for "the client" means the active client: `wait=True`,
`is_idle`, a blocking take, `Query.ask`, `Download.send`.

## Protocol

One protocol for both modes. The format of the state messages does not
change. The version stays 8: the latest release has 7, and 8 already stands
for the incompatible changes made since.

- The client sends the wanted role and the description in a new message
  right after its handshake, in the same frame. The handshake message keeps
  its layout, so a client of another protocol version is still told so.
- The server sends a `Role` message on every connection, before the
  synchronization: the connection's writer sends it in its first frame, with
  the transfer limits (active connections only) and the heartbeat, before
  anything of the queue, so a producer that still saw the previous
  connection cannot put a state message in front of it.
- Close code 4008, "full".
- A passive connection sends only error reports and answers the heartbeat.
  The server drops anything else from it with a warning.
- Heartbeat, TLS, the origin check, the token, the application version and
  the connect-pending notice work the same for both roles.

## Performance limits

Provisional, to be revisited once the new benches give numbers:

| Case | Limit |
|---|---|
| single-client mode (`max_passive_clients=0`) | within 2 % of today on the latency, burst and transfer benches |
| active client, passive clients that keep up | within 10 % of single-client mode |
| active client, one slow passive client | no measurable change against the case above |

The last two cases need new benches.

## Order of work

1. Roles, admission, the API and the protocol changes, with the flag and full
   sync for every state. This is complete on its own and is the fallback the
   queue needs.
2. The update queue for `Image`, `ImageMulti`, `Data` and `DataMulti`, where
   full resends cost most, and takes.
3. The update queue for `VecState` and `MapState`.

## Not in the first version

- **A synchronized mode**, in which every client receives the same stream
  and the slowest paces all. It would put acknowledgements from every client
  into the transfer scheduling, and a throttled viewer, such as a browser tab
  in the background, would slow the operator. It can be added later as a
  second mode.
- **Showing a `Query` read-only on passive clients.**
- **A rate cap for passive clients.**
- **A separate token or permission for viewers.**
- **Changing role without reconnecting.**

## Open points

- The count limit of the update queue and the limits of the take queue are
  set from the new benches; the plan gives the starting values.
- The provisional performance limits above are revisited with the first
  numbers of the new benches.
