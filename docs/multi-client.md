# Multiple clients (design)

**Status: design, not implemented.** This document records what was agreed
for a server that serves more than one client. When the feature lands, its
behaviour moves into [architecture.md](architecture.md) and the user guide.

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
  already paces the server.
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
receive every change.

**One token.** A configured token is required from every connection. Passive
is a convenience, not a permission: whoever may connect as a viewer may also
ask for the active role.

**Description.** A client can give a short description of itself, set once on
`ClientBuilder`. It is at most 128 bytes; a longer one is refused in the
handshake. It is a label for logs and for whoever decides a connect request,
not an identity.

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
does today.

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
like `Busy`.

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

Dropped writes are silent on the client. The server enforces the role by
itself: it drops a write that arrives on a passive connection and logs a
warning. Disabling the widgets is the application's job, one check of
`client.role()` at the top of the UI; without it the widgets snap back.

## How passive clients are synchronized

The active client keeps today's path: one ordered queue, one writer, and
acknowledgements that pace the server. Passive clients are not copies of that
stream. Each passive connection tracks, per state, what it still has to
receive:

- **Needs full sync.** A flag. The passive client will get the state's
  current content, built when its turn comes, so it is always the newest and
  costs no memory while it waits.
- **A queue of updates.** For states that can change in part, the last few
  partial updates, in order.

A change of a state updates the entry of every passive connection:

- A change that replaces the whole state, such as a `Value` set or an image
  set, clears the queue and sets the flag.
- A partial update is appended to the queue.
- When the queue then holds more than a fixed number of updates, or its bytes
  reach the size of the full state, the queue is dropped and the flag is set.
  Beyond that size a full sync is cheaper than the queue.

Both limits are built in; there is no parameter. States with partial updates
are `Image` and `ImageMulti` (updates), `Data` and `DataMulti` (add, replace,
remove), and `VecState` and `MapState` (single-item changes). Takes use the
same queue without the fallback: on overflow the oldest take is dropped.

What follows from this:

- **Joining needs nothing special.** A new passive client starts with every
  state flagged.
- **Order within a state is exact.** The entry is updated under the state's
  own lock, the lock a full sync is taken under, so an update never lands
  before or twice around its snapshot.
- **Order across states is not kept.** A passive client can briefly show a new
  value of one state next to an old value of another. Each state ends on its
  final value.
- **Bursts merge.** Two changes made back to back can reach a passive client
  as one, also on a fast link.
- **Memory is bounded.** Per passive connection and state, at most about the
  size of the state; the take queue has a fixed length.
- **The client needs no new message.** A passive client applies the update
  and synchronization messages a client handles today. It sends no
  acknowledgements.

**One thread per passive connection.** The thread goes through its entries,
small states before bulk ones and in turn, so a state that changes constantly
cannot starve the others, and writes to its own socket. Passive work never
runs on the server runtime's two workers, which serve the active client.

**Encode once.** A change is encoded into one message that the active
client's queue and the passive entries share, so a passive client costs no
second copy and no extra time under the state's lock. This changes the
message container on the active path from an owned one to a shareable one,
which the benchmarks must show as neutral for single-client mode. With no
active client connected the server still encodes updates when passive
clients are.

**No rate cap** in the first version. A passive client that keeps up receives
every change; one that does not skips by itself through the fallback.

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

class ClientInfo:            # read-only
    address: str             # "ip:port", unique per connection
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
```

`on_connect` and `on_disconnect` run for every client and now take a
`ClientInfo`, which breaks existing callbacks. A handler that stops work when
the operator leaves must check `client.role`.

Everything that waits for "the client" means the active client: `wait=True`,
`is_idle`, a blocking take, `Query.ask`, `Download.send`.

## Protocol

One protocol for both modes, version 9. The format of the state messages
does not change.

- The client's handshake gains the wanted role and the description.
- The server sends a `Role` message on every connection, before the
  synchronization.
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

- The count limit of the update queue and the length of the take queue, to be
  chosen from the benchmarks.
- Whether the base step tracks keyed states (`DataMulti`, `ImageMulti`,
  `MapState`) per key or as a whole.
- How a change marks the passive entries at the lowest cost to the producer,
  and when it wakes a passive thread.
- Whether `on_client_message` should say which client sent the report.
- Whether `on_connect` for a passive client runs when it is admitted or when
  its first synchronization is sent.
