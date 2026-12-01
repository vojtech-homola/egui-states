# Multiple clients: implementation plan

**Status: implemented on branch `feat/multi-client`, steps 1 to 8, not yet
merged.** It implements the design in [multi-client.md](multi-client.md),
which is the specification. Read the design first; this document says how the
code changes and in which order. It stays, with the design document, for the
review of the branch, and both are deleted when the feature lands; the
behaviour is in [architecture.md](architecture.md) and the README.

Paths are relative to `crates/egui-states/src/` unless they start with
`crates/`, `egui_states/`, `tests/`, `example/`, `.github/` or `docs/`.

## 0. Findings: what the code says that the design does not

Checked against the code on branch `docs/multi-client-design` (commit
`0a58d1f`). The code wins; the plan follows these findings.

1. **Protocol version 8.** The latest release tag `0.17.0` has
   `PROTOCOL_VERSION = 7`; `main` already has `8` for the unreleased
   incompatible changes since then (Request, Query, transfer reshape). By
   `AGENT.md` rule 5 the multi-client changes keep **8**. If a release is cut
   before step 3 merges, step 3 bumps to `9`.
2. **The handshake keeps its layout; role and description travel in
   `ClientHeader::Join`.** `ClientHeader::Handshake(u16, Option<u64>,
   Option<String>)` is read before the protocol version is checked
   (`session.rs`, `handshake_client`). Appending fields to it would make a
   protocol-7 client fail to parse and be closed without code 4000, so it
   would report `ConnectionLost` instead of `ProtocolMismatch`. `Join` comes in
   the same frame right after the handshake (section 1.16); the server reads
   both before it decides.
3. **`TransferLimits` is no longer the first message.** Its doc comment in
   `protocol/header.rs` says it is; the new `ServerHeader::Role` goes first.
   A passive connection gets no `TransferLimits` at all (it has no
   transfers); the client keeps its defaults.
4. **The "seat" already exists.** Every place that waits for "the client"
   reads the one `connected: Arc<AtomicBool>` and sends into the one
   `MessageSender`: `ValueCore`, `Scheduler::sendable`, `QueryCore::enqueue`
   and `QueryCore::send` (`server_core/states/query.rs`), the transfer
   engine, `Server::update`. Keeping both as "the active seat" gives the
   design's seat semantics (`wait=True`, `is_idle`, blocking takes,
   `Query.ask`, `Download.send`) without touching those paths.
5. **`SyncTrait::sync` cannot be reused as is.** Besides building the
   content it mutates active-connection bookkeeping: `ValueCore::sync` sets
   `pending = 1` and `synced = true`; the scheduler states call
   `Scheduler::begin_sync`, which clears waiting parts and makes keys wait for
   acknowledgements; `ImageMulti::sync` sends its `Reset` straight into the
   sender. Step 2 splits each into a content builder and the active
   bookkeeping.
6. **`Scheduler::lock_all` must never be taken for a passive.** Producers hold
   a `KeyLock` (a read guard on `gate`) while they wait for the active
   client's acknowledgement (`Scheduler::send_with`). A passive that asks for
   the gate's write side would wait for the active client, and while it
   waits, `parking_lot`'s fair `RwLock` holds back new producers: a passive
   would slow the active client. Passive snapshots take only the state's
   storage lock (`image`, `inner`, `storage`, `cache`, `value`, `list`,
   `map`), which every producer already takes to store its change.
7. **Disconnect cleanup is active-only.** The active `reader`/`writer` in
   `server_core/net/session.rs` call `signals.reset()` (drops the client's
   pending `Value`/`Signal` changes), reset every `Acknowledge` state, every
   `QueryCore` and every `RequestCore`. A passive teardown must call none of
   them, or a viewer leaving would drop the operator's pending changes.
8. **Where messages are encoded today**, which decides where the passive
   entry can be updated:
   - `ValueCore::set`, `ValueStaticCore::set`, `ValueTakeCore::set`,
     `Image::set_image/set_all_image/update_image`: before the state lock, and
     only while `connected`.
   - `Data`, `DataMulti`, `DataTake`: after the storage lock is released,
     under the scheduler's `KeyLock`, and only when `sendable()`.
   - `ValueList` and `ValueMap`: under their write lock.
9. **The shared container is `SenderData`, not `FastVec`.** `SenderData =
   FastVec<32>` (`server_core/net/sender.rs`); the writer turns it into
   `bytes::Bytes` with `FastVec::into_bytes` (`Bytes::from_owner`) and
   `DataReceiver::next` merges small messages in place with
   `FastVec::extend_from_data`. Producers build `Messages = Vec<(FastVec<32>,
   bool)>` (`server_core/transfer.rs`).
10. **`ValueTake` has no cache**, so a joining passive gets no `ValueTake`
    content, which matches "only cached numeric takes".
11. **The client sends acknowledgements from many places** (`Value`,
    `ValueTake`, images, data, takes, `messages.rs::handle_message` for
    unknown ids, `LaneMark`). Suppressing them per handle would be fragile; the
    plan filters them once, in the client's send path (section 1.15).
12. **The server runtime has two workers** (`server_core/server.rs`,
    `listen`, `worker_threads(2)`), confirmed.
13. **`ClientBuilder` validates nothing.** Its setters (`host`, `token`,
    `version`, `tls`, ...) store their value and `build()` cannot fail; a
    setting that cannot work surfaces on the connection attempt as
    `ConnectionState::Failed` with a `CloseReason` and `last_error()` text
    (an unusable host fails as `Unreachable` in `build_ws`). The description
    check follows that pattern (section 1.15).
14. **A client removing a key it does not hold is a no-op**
    (`client/states/data.rs` `remove`, `client/states/image.rs` `remove`), so
    a passive may be sent `Remove(key)` for a key it never received.

## 1. Internal architecture

### 1.1 Shape

```
                      producers (Python / Rust threads)
                                   |
                        state storage lock (write)
                     /                               \
        active path, unchanged                 passive marking (new)
   MessageSender -> normal/low lane     Mirror -> for each PassiveConn:
   -> writer task (server runtime)          Entry[state] under its Mutex
   <- reader task: acks pace producers      dirty bit + wake
                                                       |
                                        passive thread (one per connection,
                                        own current-thread Tokio runtime)
                                        takes entries: shared encodings, or
                                        snapshots built under the storage
                                        lock (read); writes its own socket,
                                        reads pongs and error reports
```

New module: `server_core/passive/` with

- `mod.rs`: `Hub`, `Mirror`, `PassiveConn`, `Entry`, `Update`, the
  `PassiveSync` trait, the lock-order rules in its module docs;
- `serve.rs`: the passive thread (writer, reader, heartbeat, shutdown);
- `frames.rs`: the passive frame batcher.

New public types: `Role` (`protocol/role.rs`, re-exported at the crate root
and from `server`), `ClientInfo` (`server_core/admission.rs`, re-exported
from `server`), `ClientPolicy::Passive`, `CloseReason::Full`,
`CloseReason::InvalidSettings`, `RequestError::Passive`,
`TransferError::Passive`.

**Where each new type lives, by feature.** `lib.rs` compiles `server` only
with the `server` feature, `server_core` with `server` or `python`,
`client` with `client`, `file_transfer` with any of the three, and
`protocol` always; the `python` feature does not enable `server`. So a type
that `server_core` or `python/` uses must not live in `server/`:

| Type | Lives in | Used by | Compiled under |
|---|---|---|---|
| `Role` | `protocol/role.rs` | client, `server_core`, `python`, `server` | always; `pub use` at the crate root |
| `ClientInfo` | `server_core/admission.rs`, next to `ClientPolicy` | `server_core` (seat, hub, signals), `python/pyserver.rs`, `server` | `server` or `python`; `pub use` from `server` as `ClientPolicy` is |
| `ClientPolicy::Passive` | `server_core/admission.rs` (existing enum) | as `ClientInfo` | `server` or `python` |
| `ConnectRequest::role/description` | `server/admission.rs` (existing wrapper), backed by `server_core::admission::Request` | Rust server API only | `server` |
| `Hub`, `Mirror`, `KeyedSize`, `TakeControl`, `Update`, `PassiveStats` | `server_core/passive/` | `server_core`, tests, `bench_support` | `server` or `python` |
| `TransferError::Passive` | `file_transfer/mod.rs` (the enum is not feature-gated inside the module) | client, `python/pytransfer.rs` wildcard | `client`, `server` or `python` |
| `CloseReason::Full`, `CloseReason::InvalidSettings`, `RequestError::Passive`, `RoleCell` | `client/` | client | `client` |
| `close::FULL` | `protocol/close.rs` | client (`CloseReason::CODES`), `server_core` | always |

Step 3 and step 4 check this against every configuration of the CI matrix
("What green means"), in particular `--no-default-features --features
server`, the `python` configuration, and the client-only `--features tls`
clippy run.

### 1.2 The run loop: one active seat plus a registry of passives

`server_core/net/session.rs::run` keeps its structure. What changes:

- `Session` gains `passives: Option<Arc<Hub>>` (`None` in single-client mode),
  `max_passive: usize`, and clones of two things that live on `Server`, not
  in `Session` (which every `start` builds anew): `seat:
  Arc<Mutex<Option<ClientInfo>>>`, the `ClientInfo` of the active
  connection, and `serials: Arc<AtomicU64>`, the connection counter (section
  1.3).
- `ClientReady` gains `role: Role` (asked for) and `description: String`,
  filled by `handshake_client` from the `Join` message.
- After a client comes out of `pending`, a pure function decides where it
  goes. It replaces the current `policy == ClientPolicy::Reject` check and is
  evaluated in the run loop, so it is authoritative: only the run loop admits
  connections, and passives only ever leave concurrently, which can only make
  room.

  ```rust
  enum Placement { Active, Passive, Refuse(Close) }

  fn place(asked: Role, approved: bool, policy: ClientPolicy,
           seat_taken: bool, passives: usize, max_passive: usize) -> Placement
  ```

  | Asked | Condition | Placement |
  |---|---|---|
  | Passive | `passives >= max_passive` (always in single-client mode) | `Refuse(4008)` |
  | Passive | otherwise | `Passive` |
  | Active | seat free, or `approved` | `Active` (an approved client replaces, as today) |
  | Active | seat taken, policy `Replace` | `Active` |
  | Active | seat taken, policy `Reject` | `Refuse(4003)` |
  | Active | seat taken, policy `Passive` | `Passive`, or `Refuse(4008)` when full |

  The passive limit holds even for a client the connect-request callback
  approved: approval means "accepted in the role asked for", the limit is a
  capacity.
- `Placement::Active` runs today's takeover code unchanged, except that the
  first queued message is `ServerHeader::Role(Role::Active)` (before
  `TransferLimits`), and the seat slot is written under its mutex right
  before `connected.store(true)`. It is cleared (under its mutex, after
  `connected.store(false)`) on every path that ends the connection: the
  writer's end, and the failure path of the initial synchronization
  (`session.rs`, where today `connected.store(false)` and `close_unread` run
  without a writer ever being spawned).
- **`clients()` and `is_connected()` agree at every moment:**
  `is_connected()` reads `connected`; `clients()` takes the seat mutex, reads
  the slot, and lists the active client only if `connected` is also `true` at
  that moment. Since the slot is written before `connected` becomes `true` and
  cleared only after it became `false`, `connected == true` implies a filled
  slot, so the active client is listed exactly while `is_connected()` holds.
  The window after `disconnect_client(None)` or a failed synchronization,
  where the slot still holds the old info until the writer or the failure
  path clears it, is invisible: `connected` is already `false`.
- `Placement::Passive` calls `admit_passive` (section 1.7) and continues the
  loop. The connect-request `_turn` guard is dropped after admission, so the
  next request is decided against the registry it will see.
- `Placement::Refuse(close)` uses `close_unread`, as `Reject` does today.

**What happens to passives when the active client is replaced or leaves:**
nothing. They are not part of the active connection's lifecycle: the active
writer's end (`writer` in `session.rs`) resets only active bookkeeping
(finding 7), and the passive entries are fed by producers whether or not the
seat is taken.

**Server stop.** `Server::stop` (`server_core/server.rs`) first calls
`hub.close_all(Close::new(SERVER_STOPPED, "server stopped"))`, which stores
the close in every `PassiveConn` (keeping a reason already stored, with
`get_or_insert_with`, as the active path does) and sets its `stop` event,
then proceeds as today. That early call only starts the passives closing
sooner; it cannot be the last one, because the run loop may already hold a
`ClientReady` that it admits as passive after `close_all` returned and before
it sees `stop_event`. The run loop keeps the `JoinHandle` of every passive
thread (pruned, and joined, when a thread's `done` is set). After the loop
breaks, when no further admission can happen:

0. `run` calls `hub.close_all(..)` again with the same close, which reaches a
   passive admitted in that window (and keeps every earlier reason);
1. the active connection is closed as today;
2. `run` awaits every passive's `done` event with a deadline of
   `CLOSE_TIMEOUT` (5 s); a passive that ends between frames sends its close
   frame within `PASSIVE_CLOSE_TIMEOUT` (1 s), one interrupted inside a
   frame drops its socket at once (section 1.7), so a passive normally ends
   well inside the deadline;
3. `run` returns the remaining `JoinHandle`s with the `MessageReceiver`; the
   server thread (`Server::start`'s closure in `server_core/server.rs`) then
   shuts the server runtime down with `Runtime::shutdown_timeout(1 s)`
   instead of dropping it, which makes the pending I/O of a passive that
   missed the deadline fail (the behaviour step 6 tests first), and joins
   every passive thread before it returns. A thread that panicked returns
   `Err` from `join`; the server thread logs it as an error and goes on
   joining the others (the thread's drop guard of section 1.7 has already
   done its cleanup). With the in-memory test transport the runtime shutdown
   breaks nothing, so there the join relies on every passive having seen its
   `stop`, which step 0 guarantees;
4. `Server::stop` joins the server thread, as today.

Each passive thread queues its `on_disconnect(info)` and removes itself from
the hub before its `done` is set and before it exits, so when `stop` returns
every passive's `on_disconnect` is queued, the registry is empty, and nothing
of the stopped server can race a following `start`. The passive part of
`stop` takes at most `CLOSE_TIMEOUT` + 1 s for the runtime shutdown + the
time a passive's I/O needs to fail after it (bounded by the step 6 test at
1 s): about 7 s in the worst case, and immediately when the passives are
healthy. The active part of `stop` is today's (see section 7, item 1).

**`disconnect_client`.** `Server::disconnect_client(client: Option<&ClientInfo>)`:
`None`, or the info of the current active connection (same `serial`), runs
today's code. A passive's info closes that passive with 4006
(`CLOSED_BY_SERVER`) through `hub.close(serial, close)`. Unknown or
departed clients are ignored.

**Connect requests.** `accept_client` and `decide` are unchanged apart from
passing role and description: `server_core::admission::Request` gains `role`
and `description`, so the callback sees them. Passives go through the same
one-at-a-time decision and the same `ConnectPending` notice.

### 1.3 Identity and `ClientInfo`

`ClientInfo { serial: u64, address: String, role: Role, description: String }`.
`serial` is private and is what `disconnect_client` and equality use; the
address is what users see (the design calls it unique per connection, the
serial makes that hold even when a port is reused). `role` is the granted
role. The serial comes from an `AtomicU64` that lives on `Server`, created in
`Server::new` and never reset; `Session` only holds a clone. A counter in
`Session` would restart at 0 with every `start`, and a `ClientInfo` kept from
before a `stop` could then equal the first client after the next `start`, so
`disconnect_client(stale)` would disconnect the wrong client. The seat slot
lives on `Server` for the same reason.

`server.clients()` returns the seat slot's info first, then the registry's
infos in join order (`Hub::infos()`).

### 1.4 The per-passive data structure

```rust
/// The messages of one change, encoded once and shared.
pub(crate) type Update = Arc<[(Bytes, bool)]>;   // bool: frame of its own

pub(crate) enum Entry {
    /// Value, Static, Vec, Map, Image, Data.
    Whole(Whole),
    /// ImageMulti, DataMulti: per key.
    Keyed(Keyed),
    /// ValueTake, DataTake, DataMultiTake (section 1.12).
    Takes(Takes),
}

pub(crate) struct Takes {
    full: bool,                 // send the cache (join, uncodable cached set,
                                // control overflow)
    cached: BTreeSet<u32>,      // DataMultiTake: cached keys still to send
                                // after an expanded `full`, one per turn
    queue: VecDeque<TakeItem>,  // in storage order
    takes: usize,               // number of `Take` items in `queue`
    controls: usize,            // number of `Control` items in `queue`
    bytes: usize,               // bytes of the `Take` items in `queue`
}

pub(crate) enum TakeItem {
    Take(Update),               // a take message, cached or not
    Control(Update),            // `Remove(key)` or `Reset` of a DataMultiTake
}

pub(crate) struct Whole {
    full: bool,                 // "needs full sync": build a snapshot
    base: Option<Update>,       // a shared full-content encoding (section 1.10)
    queue: VecDeque<Update>,    // partial updates after the base, oldest first
    bytes: usize,               // bytes held by `queue`, not counting `base`
}

pub(crate) struct Keyed {
    all: bool,                  // the whole collection must be resent
    keys: BTreeMap<u32, Whole>, // per key; ascending, as the active sync sorts
    queued: usize,              // sum of the keys' queue bytes
    based: usize,               // sum of the keys' base bytes
}

pub(crate) struct PassiveConn {
    info: ClientInfo,
    entries: Box<[parking_lot::Mutex<Entry>]>,   // indexed by mirror index
    dirty: Box<[AtomicU64]>,                     // one bit per mirror index
    wake: tokio::sync::Notify,
    repaint: parking_lot::Mutex<Option<f32>>,    // pending `server.update`
    stop: Event,
    close: parking_lot::Mutex<Option<Close>>,
    done: Event,
    admitted: Event,                             // set once `on_connect` is queued
    announced: AtomicBool,                       // `on_connect` was queued
    warned: AtomicU32,                           // kinds of dropped writes logged
}

pub(crate) struct Hub {
    count: AtomicUsize,                                  // passives registered
    conns: parking_lot::RwLock<Vec<Arc<PassiveConn>>>,   // join order
    states: OnceLock<Box<[Arc<dyn PassiveSync>]>>,       // by mirror index
    class: OnceLock<Box<[Class]>>,                       // Small, Bulk, LowBulk
}

/// Given to every mirrored state core at construction.
pub(crate) struct Mirror { index: u32, hub: Option<Arc<Hub>> }
```

A new connection starts with every `Whole` and `Takes` entry `full`, every
`Keyed` entry `all`, and every dirty bit set: "joining needs nothing
special".

**Mirror indices.** `Server::register` (`server_core/server.rs`) hands out
`Mirror`s for the kinds that have a `sync_rank` (Value, ValueTake, Static,
Vec, Map, Image, ImageMulti, Data, DataMulti, DataTake, DataMultiTake);
`Signal`, `Request`, `Query`, `Download` and `Upload` get none. The state
constructors (`ValueCore::new`, `Image::new`, ...) take the `Mirror`.
`Server::new` creates the `Hub` only when `max_passive_clients > 0`;
otherwise every `Mirror` has `hub: None`. `Server::finalize` installs
`Hub::states` and `Hub::class` from `StatesList` (the class is `Small` for
Value, ValueTake, Static, Vec and Map, `Bulk` for the others, `LowBulk` for
bulk states created with `low_priority`).

**Memory bound per passive and state.** S is the encoded size of the
state's content and n its number of keys, both as of the last mark (the
producer passes them, section 1.5); F is `QUEUE_BYTES_FLOOR` (64 KiB); U is
the size of the unit the passive thread is writing, which is at most the
size the state had when that unit was encoded (an older base can be larger
than today's S).

| Entry | Pending in the entry | In flight | Bound |
|---|---|---|---|
| `Whole` | a base of at most 2 max(S, F) (a larger one is dropped, section 1.5) plus queued updates below max(S, F) | U | 3 max(S, F) + U |
| `Keyed` | bases totalling at most 2 max(S, F), queues totalling below max(S, F) (both checked over the whole entry), at most 2 n + 16 key entries | U (one key) | 3 max(S, F) + U, and O(n) key entries |
| `Takes` | at most `TAKE_QUEUE_LEN` (16) takes and `TAKE_QUEUE_BYTES` (64 MiB) of takes, the newest always kept, plus at most `TAKE_CONTROL_LIMIT` (4096) controls of a few bytes each; pending cached keys cost nothing until their turn | one take or one cached key | 64 MiB + a newest take larger than that + U |

The per-key floor of the byte rule does not multiply with the number of keys:
the keyed byte rules count over the whole entry, so a thousand tiny keys can
queue at most max(S, F) in total, not a thousand times F.

The `Bytes` of a queued base or update are the same allocation the active
client's queue holds (section 1.9), so they cost nothing extra while the
active client has not sent them yet; afterwards the passive alone keeps them.

### 1.5 Marking at the lowest cost to the producer

The producer calls the `Mirror` **while it holds its state's storage lock**,
right after storing its change:

```rust
/// What a keyed producer knows under its storage lock after its change.
pub(crate) struct KeyedSize { key: usize, state: usize, keys: usize }

pub(crate) enum TakeControl { Remove(u32), Reset }

impl Mirror {
    fn full(&self);                                          // flag the whole state
    fn base(&self, base: Option<&Update>, full_size: usize); // bulk set, section 1.10
    fn update(&self, update: Option<&Update>, full_size: usize);
    fn full_key(&self, key: u32, size: KeyedSize);           // also a removal
    fn base_key(&self, key: u32, base: Option<&Update>, size: KeyedSize);
    fn update_key(&self, key: u32, update: Option<&Update>, size: KeyedSize);
    fn full_all_keys(&self);                                 // reset of a keyed state
    fn take(&self, key: u32, take: Option<&Update>, cached: bool);   // section 1.12
    fn take_control(&self, control: TakeControl, message: Option<&Update>); // DataMultiTake
    fn wants_encoding(&self) -> bool;                        // any passive registered
}
```

`full_size` and `KeyedSize` are read under the storage lock the producer
holds: the stored content's size, and for a keyed state the key's size, the
state's total and its number of keys. Step 5 adds a running total of bytes to
the keyed storages (`DataMulti`'s `MultiStorage`, `ImageMulti`'s
`ImageMultiInner`), updated under their lock; the number of keys is the map's
length. `DataTake` passes key 0.

**Every `Mirror` call under the storage lock is unconditional.** Only the
encoding before the lock is guarded by `wants_encoding()`; the call itself
always runs, with `None` when nothing was encoded, and every rule turns
`None` into the flag. A producer that skipped the call because no passive
was registered when it checked would lose its change for a passive that
joined and took its snapshot in between (see "Race with joining" below). The call costs one branch in single-client mode and one atomic load
with no passive registered.

Cost per call:

- single-client mode: `if let Some(hub) = &self.hub` fails; one predictable
  branch, no memory touched;
- multi-client mode without passives: one `Acquire` load of `hub.count`;
- with `P` passives: a read lock on `hub.conns`, then per passive one
  uncontended `parking_lot::Mutex` lock of the entry, a few field updates, an
  `Arc` clone for a queued update or base, and on a clean-to-dirty transition
  one `fetch_or` on the dirty word and one `Notify::notify_one`.

**Rules applied to a `Whole` entry.** Let `limit = max(full_size,
QUEUE_BYTES_FLOOR)`.

- `full()`: drop the base and the queue, set `full`.
- `base(Some(b), _)`: drop the queue, set `base = b`, clear `full`. A newer
  base replaces a pending one. `base(None, _)` is `full()`.
- `update(Some(u), full_size)` while `full` is set: drop `u`; the snapshot
  will contain the change. Otherwise append it after the base and the
  earlier updates. Then fall back (drop the base and the queue, set `full`)
  when any of these holds:
  - the queue holds more than `UPDATE_QUEUE_LIMIT` updates;
  - the queue's own `bytes` (the base does not count) reach `limit`: the
    passive needs a snapshot of its own, because the base is no longer the
    newest content and resending the queue is dearer than the snapshot;
  - a pending base is larger than `2 * limit`: the state has shrunk since the
    base was encoded (`Data::set` of 100 MiB, then `Data::remove` of almost
    everything), and a stalled passive must not pin a base a thousand times
    the state's size. The snapshot is then the cheaper resend.
- `update(None, _)` is `full()`.
- `QUEUE_BYTES_FLOOR` (start: 64 KiB, built in like the other limits) keeps
  small states queueable: without it, one item message of a small `VecState`
  or `MapState`, or one strip of a tiny image or buffer, would already reach
  the state's size and every change would fall back to a snapshot. Below the
  floor a snapshot is cheap anyway. It is stated once here and covers every
  byte rule of this section.

**Rules for `Keyed`:** `full_all_keys()` sets `all` and clears `keys` (the
`Reset` the passive will get supersedes them). Every per-key call while `all`
is set is dropped: the expansion of `all` (section 1.8) reads the storage, so
it contains the change, and flags every present key. Once `all` has been
expanded, per-key calls act on `keys[key]` (created on demand) with the
`Whole` rules, `full_size` being `size.key` (a removal is `full_key`: the
key's snapshot is then `Remove`). After every per-key call, the entry as a
whole is checked against the state, and **collapses to `all`** (clear `keys`,
`queued`, `based`; set `all`) when any of these holds, with `limit =
max(size.state, QUEUE_BYTES_FLOOR)`:

- `keys.len() > 2 * size.keys + 16`: the entry tracks clearly more keys than
  the state has. This bounds key churn: a server keeping a sliding window of
  10 keys (`set(k)`, `remove_index(k - 10)` for a million k) would otherwise
  leave a slow passive a million flagged keys for a state of 10, and a
  million turns of `Remove`. Collapsed, the passive gets one `Reset` and the
  10 present keys;
- `queued >= limit`: the keys' queues together reach the state's size, so a
  thousand tiny keys cannot each queue up to the floor;
- `based > 2 * limit`: the keys' bases together are far larger than the
  state (the keyed form of the shrink rule above).

**Rules for `Takes`:** section 1.12, which states the invariant they keep.

**Rules for `Takes`:** section 1.12, which states the invariant they keep.

**When the thread is woken:** only on the clean-to-dirty transition of an
entry. The thread clears a state's dirty bit before it takes the entry (and
sets it again itself when it leaves flagged keys for later turns), so a change
made while the thread works sets the bit again and the thread sees it on its
next scan; a busy thread is never notified again, and an idle one is notified
once per burst.

**Race with joining.** The argument rests on where each read happens:

- *Reads under the storage lock* (`hub.count` in the fast path, `hub.conns`
  for marking). A join pushes the conn and increments `count` in the run
  loop before it spawns the passive thread, and the thread's first snapshot
  of a state is taken under that state's storage lock. So for any producer
  there are two cases. Either it holds the storage lock before that snapshot:
  its change is stored before the snapshot reads the storage, and the
  snapshot carries it whether or not the producer saw the conn (if it saw
  it, the entry is still flagged and its mark is dropped by the rules). Or it
  takes the lock after the snapshot released it: the release/acquire of the
  lock orders it after the snapshot, which is after the thread's spawn, which
  is after the push and the increment, so it sees `count > 0` and the conn
  (even a `Relaxed` load is ordered by the lock; the code uses `Acquire` to
  say so) and marks the entry. No change is lost either way. A producer that
  still holds the old list after a leave marks an entry nobody reads;
  harmless.
- *The read before the lock*: `wants_encoding()`, which decides whether the
  producer encodes for passives. It may be stale in both directions. Seeing a
  passive that leaves before the lock only wastes one encoding. Missing a
  passive that joins before the lock makes the producer pass `None` under the
  lock, and every rule turns `None` into the flag (`full`, `base(None)`,
  `update(None)`, a cached `take(_, None, true)`), which a later snapshot
  serves. The one thing `None` may lose is an uncached take of a passive that
  joined and finished its first snapshot inside that window: a take is an
  event, delivered best effort (section 1.12). Tests 17 and 18 cover the
  window.

### 1.6 Lock order

```
state storage lock  ->  hub.conns (read)  ->  PassiveConn entry mutex
```

- Producers: storage lock, then `Mirror` (hub read, entry). Nothing else.
- Passive thread, snapshot: storage lock (read), then its entry mutex.
  Taking a base or a queue: the entry mutex alone. It never holds an entry
  mutex or the hub lock while taking a storage lock, and never holds any lock
  across an `.await`.
- Join (run loop) and leave (passive thread): `hub.conns` write with no other
  lock held.
- No passive code ever takes a scheduler lock (`gate`, `slots`, `KeyLock`,
  `Scheduler::state`) or `ValueTakeCore::lock`.

The entry mutex is a leaf. The rules go in `server_core/passive/mod.rs`
module docs, and debug builds assert "no entry lock held" when the passive
thread takes a storage lock (a thread-local counter).

**Why the entry must be updated under the storage lock:** the passive
snapshot reads the storage and clears the entry under that lock, so for every
change either the snapshot contains it and the entry does not, or the entry
gets it after the snapshot. That is the design's "order within a state is
exact". Section 1.17 shows the order of entries and wire for each producer
kind.

### 1.7 The passive thread

`admit_passive` (in `session.rs`, run loop). `on_connect(info)` must be
queued before the passive's `on_disconnect(info)`, neither may be queued when
the thread cannot be spawned, and `on_connect` keeps admission order across
passives. `SignalsManager` delivers queued events in the order they were
queued (`server_core/signals.rs`, the `indexes` list), so the order of
queueing is what callbacks see. The thread therefore waits for an
**`admitted`** event before it can do anything that queues `on_disconnect`:

1. Build `PassiveConn` (all flagged, all dirty, `admitted` clear), push it
   into `hub.conns`, increment `hub.count`.
2. Spawn `std::thread::Builder::new().name("StatesPassive")`. The thread body
   first waits for `conn.admitted` (a blocking `Event::wait`, outside any
   runtime and holding no lock). Only then does it create its **drop guard**
   (holding the conn, the hub and the signals), build a
   `tokio::runtime::Builder::new_current_thread().enable_time()` runtime and
   `block_on(passive::serve(...))`, moving the connection's `L::Sink` and
   `SocketReader<L::Source>` into it (both are `Send + 'static`). The socket
   stays registered with the server runtime's I/O driver, which only delivers
   readiness; framing, TLS encryption, encoding and copying run on the
   passive thread. Step 6 proves this works before it relies on it (risk R1).
3. If the spawn fails: remove the conn from the hub, close the client with
   4006, log an error. No thread exists, so no callback of this client is
   ever queued: neither `on_connect` nor `on_disconnect`.
4. The spawn succeeded: log `"passive client connected (addr)"`, queue
   `on_connect(info)` (section 2: at admission), keep the `JoinHandle`
   (section 1.2), and **then** set `conn.admitted`. Steps 1 to 4 run in the
   run loop without an `.await` between them, so passives are announced in
   the order the run loop admits them. Step 4 sets `conn.announced` right
   after queueing `on_connect`. As a safety net the run loop holds an
   `AdmitGuard` from the spawn until `admitted` is set, and disarms it then;
   if the run loop unwinds in between, the guard's `Drop` sets the conn's
   `stop` and then `admitted`, so the thread never waits forever: it sees
   `stop`, ends at once, and its drop guard skips `on_disconnect` because
   `announced` is not set.
5. **The drop guard** does the cleanup when the thread ends, however it ends,
   including a peer that closed at once, a `stop` set before the thread ran,
   a failure to build the runtime and a panic in `serve` (it is dropped
   during unwinding): `hub.remove(serial)`, `signals.on_disconnect(info)`
   (only if `announced`, which step 4 sets before `admitted`), then
   `done.set()`, in that order, so a viewer whose thread died is gone from
   `clients()`, its `on_disconnect` is queued once and after its
   `on_connect`, and `stop` does not wait for it. The panic itself surfaces
   when the thread is joined (section 1.2: the run loop or the server thread
   logs it). No `signals.reset()`, no acknowledgement or query or request
   reset (finding 7).

Why this cannot deadlock or leave a callback unpaired: the thread waits on
exactly one event, set by the run loop in the same synchronous block that
spawned it (or by the `AdmitGuard`), with no lock held on either side and no
dependency of the run loop on the thread; `stop` and the server thread only
join threads after `run` has left this block. `on_disconnect` is queued only
by the drop guard, which exists only after `admitted`, which is set only after
`on_connect` was queued; `on_connect` is queued only when the thread exists,
so its drop guard will run and queue the matching `on_disconnect`. Calling
`on_connect` before the spawn and compensating with an `on_disconnect` on a
failed spawn was the alternative; it was not chosen because it queues a pair
of callbacks for a client that was never served.

`passive::serve(conn, hub, sink, reader, heartbeat, signals)`:

- Spawns the **reader** as a task on the passive runtime. It loops on
  `SocketReader::next` (pongs touch `Activity` as today).
  `ClientMessage::Message` goes to `signals.client_message(info, data)`.
  Anything else is dropped: the first message of each kind per connection
  (bit in `PassiveConn::warned`) is logged as a warning naming the address
  and the kind, later ones at debug level. A read error ends the connection.
- The **writer** keeps a queue of `pending` frames across iterations of its
  loop and sends **at most one frame per iteration**, so `stop` and the ping
  tick are polled before every frame, as the active `writer` polls them
  before every frame (`session.rs`, the `biased` `select!` with
  `next_ping`). A passive sends no acknowledgements, so the pongs answering
  these pings are the only frames that refresh its `Activity`; checking the
  ping only once per turn would let one bulk unit (a 6 MiB image is 12
  chunks, about 24 s on a 2 Mbit/s link) outlast the heartbeat timeout of a
  viewer that reads normally.

  ```
  pending = [frame(Role(Passive), Heartbeat(ms))]   // the first frame, see below
  loop {
      select! { biased;
          stop              => break (between frames),
          ping tick         => heartbeat check (report_silent, break);
                               KeepAlive if no message went out since the last
                               tick; send Ping (same send helper); continue,
          ready, if !pending.is_empty() || work waiting => {},
          wake.notified()   => continue,
      }
      if pending.is_empty() {
          // build one turn, synchronous, no lock held across await
          for every dirty Small index: clear bit, states[i].take(entry, &mut batch)
          one bulk unit: on every STARVATION_GUARD-th bulk turn the next dirty
              LowBulk index (round robin) INSTEAD of a Bulk one, otherwise the
              next dirty Bulk index after the bulk cursor, or a LowBulk index
              when no Bulk index is dirty
          pending repaint: append Update(duration)
          pending = batch.frames()
      }
      send pending.pop_front() with `send_frame`, raced against `stop` and the
          heartbeat expiry (an interrupted send ends the loop, see Shutdown)
  }
  ```

  The first frame (`ServerHeader::Role(Role::Passive)` and, with a
  heartbeat, `ServerHeader::Heartbeat(ms)`) goes through the same loop and
  the same send helper, so a passive that stalls right after its handshake is
  stopped and timed out like any other.

  So small states go before bulk ones, at most one bulk unit is built per
  turn (the starvation guard's low-priority unit replaces the normal one, as
  in the active writer, where `lagging` sends a low-lane frame instead of a
  normal message), and a state that changes constantly is served once per
  round. A bulk **unit** is one `Whole` entry's base, queue or snapshot; for
  a `Keyed` entry it is the `Reset` of an `all` flag, or one key (section
  1.8); for a `DataTake` or `DataMultiTake` entry it is one item as section
  1.12 defines it. A `ValueTake` entry (small class) drains its whole queue in
  one turn; its takes are small and bounded by `TAKE_QUEUE_LEN`. When a unit
  leaves work behind, `PassiveSync::take` returns `true` and the thread sets
  the state's dirty bit again itself, so the state's next turn continues
  where this one stopped. `STARVATION_GUARD` is the active writer's constant
  (8). A single frame is at most one transfer chunk (`TRANSFER_CHUNK_SIZE`)
  or one merged frame (`FRAME_FLUSH_SIZE`), so the time between two pings is
  bounded by one frame's time on the link, as for the active client.
- The **batcher** (`frames.rs`) merges small messages into frames with the
  active writer's rules and constants: a message flagged "frame of its own"
  or above `MERGE_LIMIT` goes alone, frames stop at `FRAME_FLUSH_SIZE` or
  `MAX_MSG_COUNT`. It is a separate type on purpose, so
  `session.rs::DataReceiver` (the active path) is not touched.
- **Sending** uses `send_frame` with `unless_silent` (moved from `session.rs`
  to `server_core/net/heartbeat.rs` so both writers share it) and `stop`.
  A slow link blocks only this thread; producers keep marking entries, which
  stay bounded (section 1.4).
- **Heartbeat** is the active writer's: same interval, same timeout, same
  `KeepAlive` when nothing was sent, same `report_silent`, polled before every
  frame (above).
- **Shutdown**: `stop` (from `close_all`, `close(serial)` or the end of the
  reader) breaks the loop between frames or during a send.
  - Between frames, the writer sends the close frame from `conn.close` with
    `PASSIVE_CLOSE_TIMEOUT` (1 s); if that runs out, it drops the socket.
  - During a send, or after a failed send, it drops the socket without a
    close frame: the cancelled `send_frame` may have left a partial frame in
    the WebSocket's buffer, and `close` would first try to flush it onto the
    same full socket. The client then reports `ConnectionLost` instead of
    `ClosedByServer` or `ServerStopped`; a viewer with `Reconnect` therefore
    retries after a `disconnect_client` that caught it mid-frame. This happens
    only while that viewer's socket is full, and is documented in the README.
  - Then the reader task is aborted, `serve` returns, the runtime is dropped,
    and the drop guard does the cleanup of item 5 above; the run loop (or the
    server thread at stop) joins the thread.

**`PassiveSync`**, implemented by every mirrored state core:

```rust
pub(crate) trait PassiveSync: Send + Sync {
    /// Takes one unit of what `entry` asks for and appends its messages.
    /// Returns whether the entry still has work (flagged keys left).
    fn take(&self, entry: &Mutex<Entry>, out: &mut Vec<(Bytes, bool)>) -> Result<bool, ()>;
}
```

It first locks the entry. A base and a queue are moved out without the
storage lock. Only a flagged unit (`full`, `all`, a flagged key, a pending
cached key) needs the snapshot: it releases the entry, takes the storage lock
for reading, locks the entry again, re-reads it (a base may have arrived
meanwhile and is then taken instead), clears the flag, **releases the entry
mutex**, and only then builds the snapshot with the step-2 builder, still
under the storage read lock. Producers of that state are kept out by the
storage lock, so the entry cannot change before the snapshot is built, and
the entry mutex, a leaf every producer of every passive state touches, is
never held during a copy.

### 1.8 Full sync per state kind (builders from step 2)

| Kind (file) | Builder, used by the active `sync` and by `PassiveSync` | Passive snapshot |
|---|---|---|
| `Value` (`states/value.rs`) | `ServerHeader::serialize_value(id, type, &value)` | current value |
| `Static` (`states/value.rs`) | `ServerHeader::serialize_static` | current value |
| `ValueTake` (`states/value.rs`) | none | nothing (no cache); clears the flag |
| `Vec` (`states/vec.rs`) | `ValueList::serialize_all` | whole list |
| `Map` (`states/map.rs`) | `ValueMap::serialize_all` | whole map |
| `Image` (`states/image/single.rs`) | `Reset` or `pack_set_data(stored)` | same |
| `ImageMulti` (`states/image/multi.rs`) | active: `Reset` + every key's set, as `sync` today; per key: that key's set, or `ImageMultiHeader::Remove(key)` if gone | per unit, see below |
| `Data` (`states/data.rs`) | `Reset` or `pack_data(.., Set, ..)` | same |
| `DataMulti` (`states/data.rs`) | as `ImageMulti`, with `MultiDataHeader::Reset` / `Remove(key)` | per unit, see below |
| `DataTake` (`states/data_take.rs`) | the cached take, `blocking = false` | cached take or nothing |
| `DataMultiTake` (`states/data_take.rs`) | active: `Reset` + every cached key; per key: that key's cached take | `Reset`, then one cached key per turn (section 1.12) |

The active `sync` keeps its bookkeeping (`pending`, `synced`,
`begin_sync(&lock, messages, keys)`) around the builder; the order of the
messages it queues does not change.

**A flagged keyed state is never built as one unit.** `PassiveSync::take` on
a `Keyed` entry:

- `all` set: under the storage lock (read) and the entry lock, emit the
  `Reset` message, clear `all` and `keys`, and insert a `Whole { full: true }`
  for every key present in the storage. That is the whole unit; nothing else
  is built in this turn.
- otherwise: take the lowest key with work. A base or queue is moved out
  under the entry lock alone; a flagged key is built under the storage lock:
  the key's set if it exists, `Remove(key)` if it does not (finding 14 makes
  that safe for a key the passive never got).
- returns `true` while keys with work remain, so the thread keeps the state's
  dirty bit and serves its next key in the state's next bulk turn.

Ordering, for a key changed between the expansion and its turn: the
expansion and every producer's mark run under the storage lock, so a change
after the expansion either hits a flagged key (an update is dropped, the
snapshot built later contains it; a removal leaves it flagged and the
snapshot sends `Remove`; a complete set becomes the key's base, which is the
newest content) or creates a key the expansion did not see (it gets its own
entry by the same rules). A change before the expansion is in the storage the
expansion reads. A later `reset` sets `all` again and the next turn starts
over with `Reset`. Each key therefore ends on its stored content, and the
`Reset` always precedes the keys built after it because one thread writes
them in the order it takes them. Memory: one key's content in flight per
passive instead of the whole collection (20 images of 16 MiB: 16 MiB, not
320 MiB), plus the pending bases of section 1.4.

### 1.9 Encode once

**What changes on the active path** (step 1):

```rust
// server_core/net/sender.rs
pub(crate) enum SenderData {
    Owned(FastVec<32>),   // everything in single-client mode
    Shared(Bytes),        // a message also held by passive entries
}
```

with `len()`, `into_bytes()` (`Owned` -> `FastVec::into_bytes`, `Shared` ->
itself) and `extend_from(&SenderData)` for the merge. `MessageSender::send`
and `send_set` take `impl Into<SenderData>` (`From<FastVec<32>>` wraps
`Owned`), so producer call sites stay as they are. `transfer::Messages`
becomes `Vec<(SenderData, bool)>`; the packers keep producing `FastVec<32>`
and wrap it. `DataReceiver::next` merges into an `Owned` first message as
today; a `Shared` first message that must merge is copied into a new `Owned`
buffer once (small messages only: `MERGE_LIMIT` is 64 KiB and chunked
transfers are "frame of their own"). The writer's `into_bytes` is unchanged
for `Owned`.

In single-client mode nothing ever constructs `Shared`, so the active path is
the old code plus one enum discriminant check per message. Step 1 measures
it.

**Sharing** (step 7, every producer that gives passives a base, an update or
a take):

```rust
let shared: Option<Update> = mirror.wants_encoding()
    .then(|| pack(...).map(share))          // before any lock
    .transpose()?;
// under the storage lock: store, then, unconditionally
mirror.update(shared.as_ref(), full_size);  // or base, update_key, base_key,
                                            // take or take_control, all with
                                            // the same Option<&Update>
// after it: the active path
let messages = match &shared {
    Some(shared) => active_messages(shared),   // SenderData::Shared(bytes.clone())
    None => pack(...)?,                        // today's code, unchanged
};
```

`share` turns `Messages` into an `Update` (`FastVec::into_bytes` per message,
one small allocation each). The active client's queue and every passive hold
the same `Bytes`.

**Split image updates.** `pack_update_data` (`image/single.rs`, the per-key
variant in `image/multi.rs`, both built on `pack_image_update` in
`image/common.rs`) returns `VecDeque<Messages>`, one entry per strip of at
most `max_lines` rows, because the active client gets one strip per
acknowledgement (`Scheduler::send_update` leaves the later strips waiting).
For passives the whole update is one change: `share_parts(VecDeque<Messages>)
-> (Update, VecDeque<Messages>)` freezes every chunk once, gives passives all
strips concatenated as **one** `Update` (one queue entry, so a 64-strip
update counts once against `UPDATE_QUEUE_LIMIT`), and rebuilds the per-strip
`VecDeque<Messages>` for `Scheduler::send_update` from `SenderData::Shared`
clones of the same `Bytes`. The passive client applies the strips back to
back, which it can: acknowledgements pace only the server.

**Header-only changes.** `Data::set_header`, `DataMulti::set_header`,
`Image::set_header` and `ImageMulti::set_header` encode today after
releasing the storage lock and only when `sendable()`. Step 7 moves their
encoding before the storage lock when `wants_encoding()` (it needs only the
caller's header) and queues it as a partial update; without passives they
keep today's order. The extra time under the storage lock is the marking only
(section 1.5); the encoding runs before the lock, as `Image` already does when
connected. With no active client the producer still encodes when
`wants_encoding()` is true, as the design requires, and skips the active send
because `sendable()` is `None`. Encodings that need stored data cannot be
built before the lock (section 1.10); the producer passes `None` and the
passive falls back to the flag.

**Fallback if step 1's benches regress single-client mode by more than the
limit:** keep `SenderData = FastVec<32>` unchanged and make the passive copy
instead: `share` copies the encoded messages once (`Bytes::copy_from_slice`)
before the storage lock, and that one copy is shared by all passives. The
active path is then byte-for-byte today's, and the cost appears only with
passives registered. Steps 2 to 6 do not depend on which variant is chosen.

### 1.10 Bulk sets share their encoding

The maintainer chose "encode once" over "each passive copies the state under
its lock", so for a bulk set the shared encoding is the intended path and the
snapshot under the storage lock is the fallback (step 7).

**Producers that give a base** (`Mirror::base` / `base_key`, called under the
storage lock with the encoding made before any lock):

| Producer | Base |
|---|---|
| `Image::set_image`, `ImageMulti` set of a key | the `pack_set_data` messages |
| `Image::set_all_image`, `ImageMulti` fill of a key | the compact `Fill` message (the stored image is full pixels, so a snapshot would be large) |
| `Data::set`, `DataMulti::set` of a key | the `pack_data(.., Set, ..)` messages |

**A base must describe the whole content on its own**, because it replaces a
flag and the queue. An encoding is complete when the state has no header
type or the caller gave a header. The check belongs on `HeaderType`, not on
`WireHeader`: `HeaderType::change` (`server_core/states/header.rs`) returns
`WireHeader::KEEP` both for a state without a header type and for a state
that keeps its stored header, so the wire form cannot tell them apart. Step 7
adds `HeaderType::is_complete(header: Option<&[u8]>) -> bool` (`!has_type()
|| header.is_some()`). Today's pre-lock encoding of `Image` and `ImageMulti`
uses `known_header(.., resend = true)`, which returns `None` exactly when
that check fails, so those producers pass `None` (flag). `Data::set` and
`DataMulti::set` call `is_complete` and pass `None` when it is false. (A
`Keep` set is valid against what an up-to-date passive holds, but not against
a passive whose queue holds a header change it would drop.)

**What keeps the flag:**

- join (every entry starts flagged), and the expansion of a keyed `all`;
- overflow of a queue (section 1.5), which also drops a pending base;
- encodings that need stored data: an incomplete set (above); an `Image` or
  `ImageMulti` update with `force` and no header on a state with a header
  type (`known_header` returns `None`); `update(None)` in general;
- clears, resets and removals: `Data::clear`, `Data::reset`,
  `DataMulti::remove_index`/`reset`, `ImageMulti::remove_index`/`reset_images`.
  Their snapshot is as small as their message (`Set` of no elements,
  `Reset`, `Remove(key)`), and a `Clear` with `HeaderUpdate::Keep` is not
  complete;
- the small states: `Value`, `Static`, `VecState` set and `MapState` set.
  Their snapshot is small or built under their lock today anyway.

**Entry semantics, memory and a passive mid-send:** section 1.4 and 1.5. A
newer set replaces a pending base under the entry lock; a passive that is
already writing an older base keeps that one `Update` alive until its last
frame is written, which is the "in flight" column of the bound. It then
takes the newer base in its next turn, so it skips the sets in between, as
the design allows.

**Passive-only server:** the producer encodes the set when
`wants_encoding()` is true and no active client is connected, exactly as for
updates.

### 1.11 The active client's `Value` edits reach passives

`ValueCore::update_value` (reached from the active reader only; the passive
reader drops `Value` messages) becomes:

```rust
let mut w = self.value.write();
if w.pending == 0 {
    self.store(&mut w.value, value, signal);
    self.mirror.full();
}
```

`ValueCore::set` calls `self.mirror.full()` after `self.store(...)`, under
the same lock. Neither touches `pending`, `synced`, the message, or the
order "message first, then store": the "server wins" logic of
`docs/architecture.md` ("Concurrent `Value` writes") is unchanged, and a
dropped client write is not mirrored, because it was not stored. A passive
receives the value the server holds whenever its turn comes; acknowledgements
never involve passives.

### 1.12 Takes

- `ValueTakeCore::set`: when `wants_encoding()`, serialize before the lock
  (as today when connected), and under `self.lock.write()` call
  `mirror.take(0, .., cached = false)` **before** the wait on `self.event`
  (`wait_clear()` for a blocking take, `wait()` otherwise), which is how it
  waits for the active client's acknowledgement, so a passive never waits for
  the operator's UI. Today's early return when disconnected becomes "no
  active send"; the passive part still runs.
- `DataTake::set`: pack before `scheduler.lock(KEY)` when
  `wants_encoding()`, `mirror.take(0, .., cache)` under `self.cache.lock()`
  where the cache is stored. A passive's take therefore follows the previous
  take of the active client by at most that take's acknowledgement
  (allowed: the active client may slow passives); in a passive-only server
  nothing waits.
- `DataMultiTake::set(index, ..)`: the same, `mirror.take(index, .., cache)`
  inside its `store` closure, which runs under the cache lock.
  `remove_index` and `reset` already serialize their `Remove(key)` /
  `Reset` message before they take the cache lock; when `wants_encoding()`
  they also freeze a shared copy of it then. Under the cache lock they call
  `mirror.take_control(TakeControl::Remove(index) | TakeControl::Reset,
  shared.as_ref())` **unconditionally**: with `None` when they did not
  encode, which flags the entry, exactly as `base(None)`, `update(None)` and
  a cached `take(_, None, true)` do. Guarding the call itself with
  `wants_encoding()` would reopen the encoding gap of section 1.5 on the
  control path: a passive that joins and snapshots cached key 1 between that
  check and the lock would never receive `Remove(1)` or `Reset`, and would
  keep a removed cached value for good.
- In step 5 (before the queue), take states only flag on cached changes and
  on removals and resets, so a joining or flagged passive gets the cache;
  non-cached takes reach passives from step 7 on.

**The take entry** (`Takes` in section 1.4) keeps this invariant:

> For each passive, the messages of a take state are a sequence of
> *rounds*. A round starts with a snapshot of the cache taken at some moment
> *t* under the cache lock, followed by every take and control that
> producers applied under the cache lock after *t*, in that order, minus the
> oldest takes the queue bounds dropped. Takes applied before *t* are not
> owed, as for an active client before its synchronization; their cached
> part is in the snapshot. A new round starts only when the entry is flagged
> again.

Within a round no take is delivered twice, a removal or reset is never
overtaken by an older take of its key, and while no take is dropped the
passive's view of the cache equals the server's. **A new round delivers the
currently cached takes again** (and loses the uncached takes queued before
it): it is the take equivalent of a viewer that fell behind and gets a
snapshot instead of the stream. It happens only at join (the first round),
when a cached set, a removal or a reset falls into the encoding gap of
section 1.5 (a producer racing a join, rare), and when more than
`TAKE_CONTROL_LIMIT` controls are queued, which a passive that keeps up never
reaches (below).

The rules, all applied under the cache lock (`ValueTakeCore`: under
`self.lock`, which serializes its setters; it has no cache):

- **Flag (`full`)**, set at join, by `take(_, None, cached = true)`, by
  `take_control(_, None)`, and
  when a control would make `controls` exceed `TAKE_CONTROL_LIMIT`: clears
  the queue (and its counts) and the pending cached keys. The next turn takes
  the snapshot at *t* = now: `DataTake` sends its cached take (non-blocking)
  or nothing; `ValueTake` sends nothing; `DataMultiTake` sends `Reset` and
  puts every key cached at *t* in `cached`, to be sent one per turn (as the
  keyed expansion of section 1.8).
- **Every `take(key, ..)` first removes `key` from `cached`**: a newer take
  of the key supersedes the cache the pending key would send (a cached take
  is newer, an uncached take removed the key from the server's cache), and
  sending both would duplicate it.
- **`take(key, Some(u), _)` while `full`**: dropped. A cached take is in the
  cache the snapshot will read; an uncached one happened before *t*.
- **`take(key, Some(u), _)` otherwise**: appended as `TakeItem::Take`
  (`takes += 1`, `bytes += len`). Then, while `takes > TAKE_QUEUE_LEN` or
  `bytes > TAKE_QUEUE_BYTES` (64 MiB), and `takes > 1`, the oldest `Take`
  item is dropped; controls stay where they are, and the newest take is
  always kept, however large.
- **`take(key, None, cached = false)`**: dropped. Only the encoding gap of
  section 1.5 produces it; an uncached take is an event, delivered best
  effort.
- **`take(key, None, cached = true)`**: flag (above), so the cached take the
  producer just stored reaches the passive through the snapshot. This closes
  the encoding gap: a passive that joined and finished its first snapshot
  between the producer's `wants_encoding()` and its cache lock would
  otherwise never get that cached take.
- **`take_control(_, _)` while `full`**: dropped; the snapshot reads the
  cache after the removal or reset.
- **`take_control(_, None)`** (the producer did not encode, section 1.5):
  flag. The snapshot reads the cache after the removal or reset, which is
  exactly what the control would have told the passive.
- **`take_control(Remove(key), Some(m))`**: `key` leaves `cached`; `m` is appended
  as `TakeItem::Control` (`controls += 1`), in order with the takes.
- **`take_control(Reset, Some(m))`**: clears the queue, its counts and `cached`
  (everything before it is superseded on the client, which drops untaken
  values on a reset), then appends `m`.
- **`TAKE_CONTROL_LIMIT` = 4096** (built in). Controls are a few bytes each,
  so the limit costs at most a few tens of KiB per passive and state. It is
  set far above any ordinary burst of removals between two turns of a
  passive that keeps up: the thread drains all leading controls whenever it
  serves the entry (below), so only a slow or stalled passive can accumulate
  thousands of them, and for it a new round is the right answer. The earlier
  value of 64 would have started a new round, resending cached takes, for an
  ordinary loop of 65 removals.

The snapshot builder of `DataMultiTake` reads each pending cached key under
the cache lock and **skips a key that is no longer in the cache**. The first
rule above already removes a key from `cached` on every take of it, including
the `take(key, None, cached = false)` of an uncached set in the encoding gap,
which removes the key from the server's cache; the skip is the second line,
so a pending key can never resend a take the server no longer caches.

Why the reviewers' cases hold: a passive flagged at join drops a
`set(T1, cache)` made before its first turn, and the turn's snapshot carries
T1 once. A `remove_index(1)` goes through the queue behind a queued
`set(1, V1)` instead of flagging, so key 1 is not resurrected and queued
uncached takes of key 2 survive. A burst of 65 removals is 65 queued controls,
far below the limit, so a passive that already took cached key 1 does not get
it again.

**Draining.** A `ValueTake` entry (small class) sends its whole queue in one
turn. A `DataTake` or `DataMultiTake` entry (bulk class) sends one item per
turn, in this order of preference: the snapshot of a flag (for
`DataMultiTake` the `Reset` alone, which fills `cached`); one pending cached
key (lowest first); otherwise **all leading controls** of the queue, then one
take if one follows them. A queue that holds only controls (a lone
`remove_index` or `reset`) is therefore drained in one turn and never waits
for a take. `take` returns `true` while work remains, and the thread sets the
dirty bit again (section 1.7). Pending cached keys go before the queue; they
are disjoint from it per key by the rules above (any take or removal of a key
removes it from `cached`, and a `Reset` empties `cached`), so the order per
key holds.

The shared take message keeps its `blocking` flag; a passive client never
acknowledges (section 1.15), so the flag only means "keep until taken" on the
viewer.

### 1.13 Repaint

`Server::update(duration)` additionally calls `hub.repaint(duration)`: for
each passive it keeps the smallest pending duration (0 wins) and wakes the
thread, which appends `ServerHeader::Update(d)` at the end of its turn. The
client already repaints after every frame that changed a state
(`client.rs::receive`), so passives need no repaint of their own after a
snapshot.

### 1.14 Callbacks and server API

**Callbacks.** `SignalsManager::on_connect(info)`, `on_disconnect(info)` and
`client_message(info, message)` pass the `ClientInfo` as an attachment
(`set_attached`, as `ON_CONNECT_REQUEST_ID` does today); `on_connect` and
`on_disconnect` have an empty payload, `client_message` keeps the text as its
payload. The Rust callbacks read the attachment as `on_connect_request` does.
Python registers a dispatcher per event, as `_decide_connect_request` does,
which asks `StateServerCore.client_event(id) -> _ClientInfo | None` and calls
the user's function. Without an `on_client_message` callback the server logs
`the client <address> (<role>) reported: <text>`, cut as today
(`MAX_CLIENT_MESSAGE`). `on_connect` runs for the active client where it runs
today, and for a passive at admission (section 2).

The Python signal registry keeps an entry for each of these ids:
`StateServerCore::signal_get` (`python/pyserver.rs`) looks the claimed id up
in `signals_types` and raises "Signal with ID ... not found" without calling
any callback when it is missing; `ON_CONNECT_REQUEST_ID` has its
`PyObjectType::Empty` entry for that reason. Step 4 therefore changes the
types instead of removing them: `ON_CONNECT_ID` and `ON_DISCONNECT_ID` become
`PyObjectType::Empty` (the payload is empty, the `ClientInfo` comes from the
attachment), `CLIENT_MESSAGE_ID` stays `PyObjectType::String` (the payload is
still the text). The dispatchers receive the decoded payload as today and ask
for the attachment.

**The generated Rust server forwards these methods.** `build_scripts/rust.rs`
generates the `StatesServer` wrapper of every generated server, with
forwarding methods `disconnect_client(&self)`, `on_connect(Fn(String))`,
`on_disconnect(Fn())`, `on_client_message(Fn(String))` and no `clients()`.
`counter_server`, `showcase_server`, `tests/rust-integration` and
`tests/generated-code-consumer` regenerate it in their `build.rs`, so the
generator changes in the same step as `StateServer` (step 4): the forwarding
methods take the new signatures, a `clients()` forwarder is added, and every
path is fully qualified (`s::ClientInfo`, `::std::option::Option<&s::ClientInfo>`,
`::std::vec::Vec<s::ClientInfo>`, `::std::string::String`), as
`tests/generated-code-consumer/awkward.rs` requires of generated code. The
generated Python `StateServer` (`build_scripts/python.rs`) forwards none of
these methods (it inherits them from `StateServerBase`), and
`crates/egui-states/tests/build_scripts_codegen.rs` does not pin their text;
both change only in step 6, for `max_passive_clients`.

**Python first** (`egui_states/server.py`, `egui_states/_core.pyi`,
`python/pyserver.rs`, generated `StateServer` in `build_scripts/python.rs`),
the design's API plus the decided `on_client_message`:

```python
class Role(Enum): Active = 0; Passive = 1
class ClientPolicy(Enum): Replace = 0; Reject = 1; Passive = 2
class ClientInfo:  # read-only; address, role, description; ==/hash by connection
StateServer(..., client_policy=ClientPolicy.Replace, max_passive_clients=0)
server.is_connected() -> bool
server.clients() -> list[ClientInfo]
server.disconnect_client(client: ClientInfo | None = None) -> None
server.on_connect(func: Callable[[ClientInfo], Any])
server.on_disconnect(func: Callable[[ClientInfo], Any])
server.on_client_message(func: Callable[[ClientInfo, str], Any])
server.on_connect_request(func: Callable[[ConnectRequest], bool])  # + role, description
```

`ClientPolicy.Passive` with `max_passive_clients == 0` raises `ValueError`
in the constructor (Python) and returns an error from `StateServer::new`
(Rust), checked in `ServerConfig::new` next to the request-timeout check.

Rust mirrors it: `ServerOptions { client_policy, max_passive_clients: usize,
.. }` (`server/options.rs`), `server_core::admission::AdmissionSettings`
gains `max_passive`, `ClientPolicy::Passive` (`from_code(2)`),
`StateServer::clients() -> Vec<ClientInfo>`,
`StateServer::disconnect_client(&self, client: Option<&ClientInfo>)`,
`StateServer::on_client_message(Fn(ClientInfo, String) -> R)`,
`ConnectRequest::role()` and `description()`, `ClientInfo` with
`address()`, `role()`, `description()`.

### 1.15 The client side

**Role state** (`client/client.rs`, `client/messages.rs`):

- `ClientInner` gains `asked: AtomicU8` (role of the last effective
  `connect` call) and shares an `Arc<RoleCell>` with
  `client::messages::MessageSender`, which the state handles hold.
  `RoleCell` holds the effective role: the last granted one, or the asked one
  before any grant. `Upload` holds no `MessageSender` (it has `endpoint`,
  `engine` and `view`, `client/states/file_transfer.rs`;
  `StatesCreatorClient::upload` in `client/states_creator.rs` builds it), so
  `StatesCreatorClient` also gives every `Upload` a clone of the
  `Arc<RoleCell>`.
- `Client::connect()` = `connect_as(Role::Active)`. `connect_as(role)`
  **changes nothing, the asked role included,** while a connection is
  established or an attempt runs (`Connected`, `Connecting`,
  `WaitingForApproval`) and the user has not disconnected; otherwise a
  `connect_as(Passive)` on a connected active client would silently change
  what the next automatic reconnect asks for. In every other state
  (`NotConnected`, `Disconnected`, `Failed`, `Reconnecting`, or after
  `disconnect()` even before the old connection has ended) it stores
  `asked`, updates the effective role if nothing was ever granted, and does
  what `connect` does today. So `disconnect()` followed by
  `connect_as(other)` changes the role, as the design says.
- `Client::role() -> Role` reads the effective role. After a disconnect it
  keeps the last grant.
- An automatic reconnect asks for `asked`.

**Handshake** (`client/client.rs` around `ClientHeader::serialize_handshake`,
`protocol/client_side.rs`): the first frame carries `Handshake(8, version,
token)` followed by `Join(role, len)` with the description's UTF-8 bytes as
payload. `ClientBuilder::description(impl Into<String>)` sets it (empty by
default).

**A description that is too long** is caught by the client first, in the
manner of the other builder settings (finding 13): `description()` stores
it; each connection attempt in `start_gui_client` checks it before it opens
the socket, and a description over 128 bytes ends the attempt at once in
`ConnectionState::Failed` with `last_reason() == Some(CloseReason::InvalidSettings)`
and `last_error() == "the client description is 140 bytes; at most 128 are
allowed"`. `Retry::after(InvalidSettings)` is `None`: no reconnecting, as for
a token or version mismatch. It works the same in the browser, where nothing
is opened either. `CloseReason::InvalidSettings` is a client-side reason with
no close code ("the client's settings cannot work"), documented as such next
to `Unreachable`. The server keeps its own check as a second line for
clients that do not check (another implementation, a modified client): it
closes with 4004 and the reason "the client description is longer than 128
bytes"; such a client reports `CloseReason::Refused` with that text in
`last_error()`. An `egui_states` client never reaches it.

**Granted role:** `await_answer` returns the first message after any
`ConnectPending`; it must now be `ServerHeader::Role(role)`. The client
stores the grant (and requests a repaint, so the UI can disable widgets)
before it applies any state message. Any other first message ends the
attempt as a protocol error (`CloseReason::ConnectionLost`, "the server did
not send the granted role").

**Send filter:** the session's send path (`MessagesSerializer::next` in
`client/messages.rs`) is told the granted role; on a passive connection it
drops every `ChannelMessage` except `Message` (error reports). This is where
acknowledgements, `LaneAck`, transfer frames and anything a handle missed are
stopped. Today `next` turns the first received message into a frame and
returns it after draining what else is queued; with the filter it **loops**:
a dropped first message is skipped and `next` waits for the next one, dropped
messages in the drain are skipped, and a frame is returned only when it holds
at least one message. It never emits an empty frame, and a closed queue still
returns `None`.

**Write blocking in the handles** (local effect, per the design's table):

| Handle (file) | Passive behaviour |
|---|---|
| `Value::set`, `set_signal` (`client/states/values.rs`) | return before storing or sending |
| `Value::edit`, `edit_signal` | `f` runs on the copy it already gets; the result is returned, the copy dropped |
| `Value::write`, `write_signal` | `f` runs on a clone (`T: Clone` is already required); dropped |
| `Diff::set`, `set_signal`; `ValueAtomic` and `DiffAtomic` equivalents | as `set` |
| `Signal::emit` | dropped |
| `Request::send` (`client/states/request.rs`) | returns `true`, status `Failed(RequestError::Passive)` |
| `Upload::send_*` (`client/states/file_transfer.rs`) | every `send_*` (`send_bytes`, `send_file`, `send_files`, `send_file_with`, `send_files_with`, the `_async` and `send_file_with_dialog` variants) checks its `RoleCell` first and fails with `TransferError::Passive` before a dialog opens, a picker future or reader thread starts, or the engine is touched |
| `Query` (`client/states/query.rs`) | nothing to do: the server never sends questions to a passive, so `is_pending()` stays `false` |
| takes, getters, error reports | unchanged |

The handles read the effective role, so after a passive connection ends they
keep blocking: a viewer that lost its connection does not write locally while
it is away, as the design requires.

**No transfer machinery on a passive connection.** `run_session`
(`client/client.rs`) attaches the transfer engine and starts its pump and
sink tasks for every connection today. It receives the granted role (the
`first` message is now `Role`), and for `Passive` it neither attaches the
engine nor starts the pump and sink tasks; the send task gets a closed chunk
channel.

**Close reason:** `close::FULL = 4008`; `CloseReason::Full` ("the server
admits no more passive clients"), added to `CloseReason::CODES` and
`Display`; `Retry::after` retries it with `busy_delay`, like `Busy`;
`Reconnect` docs list it.

All of this compiles for `wasm32-unknown-unknown`: `RoleCell` uses atomics
only, and the description check runs in the shared attempt code, not in the
native-only opening.

### 1.16 Protocol changes

All variants are appended, so existing indexes stay
(`header_variant_indexes_are_stable` gets the new ones).

```rust
// protocol/role.rs (new); variant order is the wire format
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Role { Active, Passive }

// protocol/header.rs
pub(crate) enum ClientHeader {
    ...,                      // 0..=11 unchanged
    /// The role the client asks for and the length of its description, which
    /// follows as UTF-8. Sent right after `Handshake`, in the same frame.
    Join(Role, u32),          // index 12
}
pub(crate) enum ServerHeader {
    ...,                      // 0..=21 unchanged
    /// The role the server granted. The first message of every accepted
    /// connection, before the synchronization.
    Role(Role),               // index 22
}

// protocol/close.rs
/// The server admits no more passive clients.
pub(crate) const FULL: u16 = 4008;
```

Server side: `server_core/net/socket_reader.rs` gains
`ClientMessage::Join(Role, Bytes)`; `handshake_client` reads `Handshake`,
runs `check_handshake` (protocol, token, version, unchanged order), then
requires the next message **of the same frame** to be `Join`. Today
`SocketReader::next` reads a new frame when nothing of the current one is
left, so a protocol-8 `Handshake` without `Join` would wait up to
`HANDSHAKE_TIMEOUT` for another frame and then accept a `Join` from it.
`SocketReader` therefore gains `next_in_frame(&mut self) -> Option<Result<ClientMessage, String>>`,
which parses the next message of the frame it holds and returns `None` at
once when the frame is exhausted, without reading. `handshake_client` uses
it; `None`, or any message other than `Join`, is logged and closed at once
like a malformed handshake. A description that is not
UTF-8 or longer than 128 bytes is refused with 4004 (section 1.15), checked
after the token, so an unauthenticated peer learns nothing new.
`ServerHeader::Role` returns `false` from `changes_state`.

`PROTOCOL_VERSION` stays `8` (finding 1). Steps 7 and 8 change no wire format.

### 1.17 Ordering of entries and wire, per producer kind

The claim: for every producer kind, the order of changes in a passive's
entry equals the order in which the storage applied them, and the active
client receives them in today's order. Evidence from the code, and what
step 7 changes:

**Scheduler states** (`Data`, `DataMulti`, `Image`, `ImageMulti`,
`DataTake`, `DataMultiTake`). A producer runs
`lock = scheduler.lock(key)` (`Scheduler::lock`: `gate.read()`, then the
key's `Slot::producer` mutex via `lock_arc`), then the storage write lock to
store, releases the storage lock, packs (`Data`, `DataMulti`, `DataTake`) or
uses its pre-lock encoding (`Image`), then `send_set`/`send_update` ->
`send_with`, which waits for `slot.event` (the previous transfer's
acknowledgement), takes `Scheduler::state`, queues into the `MessageSender`
and only then drops the `KeyLock` (it is the `lock` argument, dropped when
`send_with` returns, after the optional `wait`). The removals and resets
take the same locks: `DataMulti::remove_index` takes `scheduler.lock(index)`,
`DataMulti::reset` takes `lock_all` (the gate's write side), each before the
storage lock.

- *Two producers on the same key*, A before B: B cannot take the key's
  `Slot::producer` mutex until A's `send_with` has queued A's messages and
  returned. So A stores before B (storage order), A's mark happens under A's
  storage lock before B's (entry order: the entry is marked under the storage
  lock, section 1.6), and A is queued for the active client before B even
  stores (wire order). Step 7 moves only the encoding, which reads the
  caller's input, before `scheduler.lock(key)`; it adds no lock and changes
  neither order. Guarantee: the key's `Slot::producer` mutex.
- *Producers on different keys* of one keyed state: their `KeyLock`s do not
  exclude each other, so the storage write lock decides their store order
  and their entry order (both under it). Each key has its own `Whole` in the
  passive's `Keyed` entry, so the passive keeps the order per key and, like
  the active client, not across keys: the scheduler's docs already say
  "changes of different keys can overtake each other" on the wire. The active
  order is today's, because step 7 does not touch `send_with`.
- *Operations on every key* (`lock_all` in `DataMulti::reset`,
  `ImageMulti::reset_images`): the gate's write side waits for every `KeyLock`, so
  no per-key producer is between storing and queuing; `full_all_keys` is
  marked under the storage lock after all earlier stores.
- *`DataMultiTake`*: sets store and mark in the `store` closure, which
  `send_set_stored` runs under the key's `KeyLock` after the key is idle and
  holds until the set is queued; `remove_index` and `reset` take only the
  cache lock and queue under it (`send_now`), and from step 7 they call
  `take_control` under it too. The cache lock orders stores, marks, controls
  and the active queuing of removals; sets of one key are ordered by its
  `KeyLock`. Step 7 adds no lock.

**Lock-ordered states** (`Value`, `Static`, `ValueTake`, `Vec`, `Map`): the
message is queued and the change stored under one write lock (`ValueCore::set`
queues "message first, then store" under `value.write()`; `ValueList`
serializes and sends under `list.write()`), so that lock orders storage,
wire and, since the mark is made under it, the entry. `ValueTakeCore::set`
serializes setters with `self.lock.write()`, under which the take is queued
for passives and later for the active client.

## 2. The design's open points, resolved

1. **Count limit of the update queue and length of the take queue.** Start
   with `UPDATE_QUEUE_LIMIT = 32` updates per state (per key for keyed
   states), `TAKE_QUEUE_LEN = 16` takes and `TAKE_QUEUE_BYTES = 64 MiB`,
   always keeping the newest take; constants in `server_core/passive/mod.rs`.
   The `passive` bench (section 4) decides the first two in step 7: the "keep
   up" cases on loopback and a 1 Gbit/s relay must see no fallback to a
   snapshot (counted by `PassiveStats`, see section 4), and
   the "slow" case must stay within its memory bound. Lower the count if the
   slow case's queued bytes dominate; raise it only if a keeping-up passive
   falls back. Reason for 32: a passive that keeps up drains its queue every
   turn, so the count only matters for bursts, and 32 small updates are
   cheaper than one snapshot of any state worth queuing.
2. **Keyed states: per key.** `DataMulti` and `ImageMulti` are tracked per
   key from step 5 on (`Entry::Keyed`, section 1.8). `MapState` is tracked as
   a whole until step 8. `DataMultiTake` is a take entry (section 1.12) whose
   flag expands into `Reset` and one cached key per turn.
   Also built in: `QUEUE_BYTES_FLOOR = 64 KiB` (section 1.5) and
   `TAKE_CONTROL_LIMIT = 4096` (section 1.12).
3. **Marking at the lowest cost, and waking.** Section 1.5: the `Mirror` is
   `None`-checked in single-client mode, one atomic load with no passives,
   and per passive one leaf mutex; the thread is woken only on an entry's
   clean-to-dirty transition. If the `hub.conns` read lock shows up in the
   "keep up" bench, replace it with an atomically swapped snapshot
   (`Arc<[Arc<PassiveConn>]>` behind a `parking_lot::Mutex` taken only to
   clone the `Arc`, or the `arc-swap` crate); the entry protocol does not
   change.
4. **`on_client_message` says which client sent it:** decided, section 1.14.
5. **When `on_connect` runs for a passive.** At admission, when its entries
   are registered and flagged. That is the passive equivalent of today's
   active `on_connect`, which runs once the initial synchronization is
   queued, not sent. A state set in the callback reaches the passive anyway,
   since everything is flagged. Waiting for the first full round would make
   the callback's timing depend on the viewer's link.

## 3. Steps

### What "green" means

Every step passes these checks, taken from `.github/workflows/ci.yml`, plus
`uvx ty check`, which CI does not run. "All checks" below means this whole
list; a step names the parts it adds to.

1. Lint and docs:
   - `cargo fmt --all --check`
   - `uvx ruff@0.17.3 check .` and `uvx ruff@0.17.3 format --check .`
   - `RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p egui_states -p egui_states_macros --features "egui_states/rfd egui_states/tls"`
   - `uvx ty check`
2. Clippy, every configuration with `-- -D warnings` (the `python`
   configuration needs `uv venv --python 3.12` first):
   - `cargo clippy --locked --all-targets`
   - `cargo clippy --locked -p egui_states --no-default-features --features server --all-targets`
   - `cargo clippy --locked -p egui_states --features "server build_scripts python" --all-targets`
   - `cargo clippy --locked -p egui_states --features "server rfd" --all-targets`
   - `cargo clippy --locked -p egui_states --features "server tls" --all-targets`
   - `cargo clippy --locked -p egui_states --no-default-features --features "server tls" --all-targets`
   - `cargo clippy --locked -p egui_states --features tls`
   - `cargo clippy --locked -p egui_states_bench --all-targets`
3. Rust tests (CI runs them on Linux, Windows and macOS):
   - `cargo test --locked --no-fail-fast -- --test-threads=1`
   - `cargo test --locked -p egui_states`
   - `cargo test --locked -p egui_states --no-default-features --features server --lib`
   - `cargo test --locked -p egui_states --features "server tls" --lib`
   - Linux: `LD_LIBRARY_PATH="$(uv run --no-sync python -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))')" uv run --no-sync cargo test --locked -p egui_states --features "server build_scripts python" --lib -- --test-threads=1`
   - `cargo test --locked -p example_smoke_tests`
4. Python tests: `uv run --no-sync python -m pytest tests/python example/tests/python -ra`
   (CI: Python 3.12 to 3.15t on Linux, 3.12/3.15/3.15t on Windows and macOS).
5. Wasm client:
   - `cargo check --locked --target wasm32-unknown-unknown -p egui_states`
   - the same with `--features rfd` and with `--features tls`
   - `cargo check --locked --target wasm32-unknown-unknown -p showcase_gui`

Generated bindings are regenerated, never edited: `cargo build -p
counter_gui`, `cargo build -p showcase_gui`, and `cargo run -p
egui_states_test_support --bin prepare-test-bindings`.

**Benches 2 %** means: run `cargo bench -p egui_states_bench --bench
latency`, `--bench burst` and `--bench transfer` (and `--bench internals`
where named) on the parent commit and on the step, on the same idle machine,
three runs each, alternating; every case's median must be within 2 % of the
parent, or within the parent's own run-to-run spread when that is larger
(then raise `EGUI_BURST_REPEATS` and the criterion sample size and repeat).
Put the table in the pull request description.

### Step 1: `refactor: make the server's queued messages shareable`

- **Files:** `server_core/net/sender.rs` (`SenderData` enum, `From`,
  `MessageSender::send`/`send_set` take `impl Into<SenderData>`),
  `server_core/transfer.rs` (`Messages`), `server_core/net/session.rs`
  (`DataReceiver::next` merge, writer `into_bytes`, the held transfer frames
  `FastVec::Heap(message)` -> `SenderData::Owned`), `server_core/states/vec.rs`
  and `map.rs` (`serialize_all` return type), `server_core/states/scheduler.rs`
  (every function that queues a message takes `impl Into<SenderData>` instead
  of `FastVec<32>`: `send_control`, `send_after`, `send_control_all`,
  `send_unacked`, `send_now`, besides the `Messages` of `send_set`,
  `send_update`, `begin_sync`; step 7 shares encodings through all of them),
  `server_core/packer_reference.rs`, tests that build `FastVec::Heap`
  messages.
- **Change:** section 1.9, first part. No producer builds `Shared` yet.
- **Tests:** unit tests in `session.rs` `tests`: `DataReceiver` merges an
  `Owned` after a `Shared`, a `Shared` after an `Owned`, keeps a large
  `Shared` alone, and produces the same bytes as the all-`Owned` case; a
  `SenderData` model test like `fast_vec_appends_match_a_vec_model...`.
- **Checks:** all checks. Benches 2 % on latency, burst, transfer, plus
  `internals`. This is the measurement the design asks for; on failure switch
  to the fallback of section 1.9 here, before anything depends on it.
- **Docs:** rustdoc of `SenderData`. No user docs.

### Step 2: `refactor: build each state's synchronization as messages`

- **Files:** every `impl SyncTrait` in `server_core/states/` (`value.rs`,
  `vec.rs`, `map.rs`, `image/single.rs`, `image/multi.rs`, `data.rs`,
  `data_take.rs`), `server_core/states/scheduler.rs` if `begin_sync` needs a
  `Messages` that already contains the `Reset`.
- **Change:** split each `sync()` into a builder that takes the storage guard
  and returns `Messages` (section 1.8 table), plus per-key builders for
  `ImageMulti` and `DataMulti` (set or remove of one key) and a builder of
  the `Reset` alone. `sync()` keeps its locks and bookkeeping and queues the
  builder's output; `ImageMulti::sync` queues its `Reset` as the first
  builder message instead of sending it directly, same order on the wire.
- **Tests:** existing sync tests unchanged and green; new unit tests that the
  builder output equals what `sync()` queued before (byte comparison) for
  every kind, including the "not set" / `Reset` cases and per-key builders
  for present and removed keys.
- **Checks:** all checks. Benches 2 % (the active initial sync path changed
  shape).
- **Docs:** rustdoc on the builders.

### Step 3: `feat!: add client roles to the connection handshake`

- **Files:** `protocol/role.rs` (new), `protocol/mod.rs`, `protocol/header.rs`
  (`ClientHeader::Join`, `ServerHeader::Role`), `protocol/client_side.rs`
  (`serialize_join`, `changes_state`, `ServerHeader::payload_len` for
  `Role`), `protocol/server_side.rs` (`ClientHeader::payload_len` returns the
  description length of `Join`), `protocol/close.rs` (`FULL`),
  `lib.rs` (re-export `Role`; `PROTOCOL_VERSION` stays 8, re-check the latest
  tag), `server_core/net/socket_reader.rs` (`ClientMessage::Join`,
  `next_in_frame`), `server_core/net/session.rs`
  (`handshake_client`, description check, `ClientReady.role/description`,
  `Role(Active)` first, every passive request refused with 4008 since no
  passive mode exists yet), `client/client.rs` (`connect_as`, `role`,
  `RoleCell`, handshake frame, description check in `start_gui_client`,
  `await_answer` grant, `CloseReason::Full` and `InvalidSettings`,
  `Retry::after`, `ClientBuilder::description`), `client/messages.rs`
  (`MessageSender` role, `MessagesSerializer` filter that loops past dropped
  messages),
  `client/states/values.rs`, `request.rs`, `file_transfer.rs` (write
  blocking; `Upload` gets the `RoleCell`), `client/states_creator.rs`
  (hands the `RoleCell` to `Upload`), `file_transfer/mod.rs`
  (`TransferError::Passive`), `server_core/admission.rs` (`Request` carries
  role and description). `python/pytransfer.rs` needs no change: its `kind`
  maps unknown `TransferError`s with a wildcard (`_ => 7`).
- **Existing tests this step breaks** (raw wire: they send `Handshake`
  without `Join`, or expect `TransferLimits` first, or match `ClientHeader`
  exhaustively). Found by searching for `ClientHeader::Handshake(`,
  `serialize_handshake(` and `ServerHeader::TransferLimits` in test code;
  line numbers are where they are today:
  - `server/state_server.rs` tests: the frame expectation
    `[TransferLimits, Heartbeat]` (~2192), the raw handshakes of the
    version/token tests (~2229 to 2276, ~2321, ~2483) and the header filter
    (~2458);
  - `server_core/states/data.rs` tests: the raw handshake (~1580) and the
    skipped headers `Update | TransferLimits` (~1627), which must also skip
    `Role`;
  - `server_core/net/session.rs` `run_tests`: the `handshake()` helper
    (~1464), the `TransferLimits` expectations (~2318, ~2486);
  - `python/pyserver.rs` tests: the raw handshake (~2502);
  - `client/messages.rs` tests: the exhaustive `ClientHeader` match of the
    `headers` helper (~1084) needs a `Join` arm.
- **Change:** sections 1.15 and 1.16. In this step a passive is always
  refused, so single-client behaviour is today's plus the `Role(Active)`
  message.
- **Tests:**
  - unit (`protocol/header.rs`): variant indexes 12 and 22; `Role` order;
  - unit (`session.rs` `run_tests`, memory transport): the first message of an
    accepted connection is `Role(Active)`; a passive request is closed with
    4008; a protocol-7 handshake without `Join` still gets 4000; a protocol-8
    `Handshake` alone in its frame is closed at once (well before
    `HANDSHAKE_TIMEOUT`), even when a `Join` follows in a second frame; a
    129-byte description gets 4004; the connect-request callback sees role
    and description;
  - unit (`client/client.rs`, `client/messages.rs`, `client/states/*`): every
    row of the handle table with a passive `RoleCell` (nothing stored, nothing
    queued, `edit`/`write` return the closure's result, `Request` status
    `Failed(Passive)`, every `Upload::send_*` fails with `Passive` without
    opening a dialog or starting a reader); the serializer drops `Ack`,
    `AckKey`, `LaneAck`, `Raw`, `Value`, `Signal`, `Request*`, `Query*` and
    keeps `Message` when passive, never returns an empty frame (a queue of
    only dropped messages followed by one `Message` yields one frame with
    that message), and still returns `None` on a closed queue; `role()`
    before a grant, after a grant,
    after a disconnect; `connect_as` while `Connected`, `Connecting` or
    `WaitingForApproval` changes neither the asked role nor the effective
    one, and `disconnect()` then `connect_as(other)` does;
    `Retry::after(Full) == busy_delay`;
    `Retry::after(InvalidSettings) == None`; a 129-byte description fails
    the attempt with `InvalidSettings` and the message of section 1.15
    without opening a connection (a listener in the test sees no accept);
  - section 4 item 21, its unit part;
  - Rust integration (`tests/rust-integration`): a real client reports
    `Role::Active`; `connect_as(Role::Passive)` fails with
    `CloseReason::Full` and retries with the busy delay;
  - Python: none (no Python client).
- **Checks:** all checks; the wasm checks matter here because the client
  changes. Benches 2 % on latency and burst (one more message per
  connection, one more check per client write).
- **Docs:** rustdoc for `Role`, `Client::connect_as`, `Client::role`,
  `ClientBuilder::description` (the 128-byte limit and how it fails),
  `CloseReason::Full`, `CloseReason::InvalidSettings`,
  `RequestError::Passive`, `TransferError::Passive`, `Reconnect`;
  `docs/architecture.md` "Admitting a client" (role in the handshake, `Role`
  message first); README "One client at a time" mentions the granted role.

### Step 4: `feat!: describe clients with ClientInfo in the server API`

- **Files:** `server_core/admission.rs` (`ClientInfo`, beside
  `ClientPolicy`), `server/admission.rs` (`ConnectRequest::role/
  description`), `server/mod.rs` (re-exports `ClientInfo` and `Role`),
  `server/state_server.rs`
  (`on_connect`, `on_disconnect` take `Fn(ClientInfo)`, `on_client_message`
  takes `Fn(ClientInfo, String)`, `clients()`,
  `disconnect_client(Option<&ClientInfo>)`), `server_core/server.rs`
  (`Server::clients`, `disconnect_client(Option<..>)`),
  `server_core/net/session.rs` (`on_connect/on_disconnect(info)`,
  `client_message(info, ..)`, the seat written and cleared as section 1.2
  says, including the failure path of the initial synchronization),
  `server_core/server.rs` (the seat slot and the serial counter live on
  `Server`, created in `Server::new` and handed to every `Session`;
  `clients()` reads seat and `connected` as section 1.2 says),
  `server_core/signals.rs` (attachments for ids 1 to 3, the log line of
  section 1.14), `python/pyserver.rs` (`_ClientInfo`, `clients()`,
  `disconnect_client(serial)`, `client_event(id)`, `_ConnectRequest.role/
  description`; the `signals_types` entries for ids 1 to 3 stay, with
  `ON_CONNECT_ID` and `ON_DISCONNECT_ID` as `PyObjectType::Empty` and
  `CLIENT_MESSAGE_ID` as `PyObjectType::String`, section 1.14),
  `egui_states/server.py` (`Role`, `ClientInfo`, `ConnectRequest.role/
  description`, dispatchers, `clients`, `disconnect_client(client=None)`,
  `on_client_message`), `egui_states/__init__.py`, `egui_states/_core.pyi`,
  **`build_scripts/rust.rs`** (the generated `StatesServer` forwarders of
  section 1.14: new signatures for `on_connect`, `on_disconnect`,
  `on_client_message`, `disconnect_client`, a new `clients()`, fully
  qualified paths). The Rust servers generated from it are rebuilt by their
  `build.rs` (`counter_server`, `showcase_server`, `tests/rust-integration`,
  `tests/generated-code-consumer`); nothing generated is edited by hand.
- **Existing tests this step breaks** (old callback and `disconnect_client`
  signatures; found by searching for `.on_connect(`, `.on_disconnect(`,
  `.on_client_message(` and `.disconnect_client(` in test code):
  - `server/state_server.rs` tests: `on_connect(move |address| ..)` (~2296),
    `on_client_message(move |value| ..)` (~2301), `on_disconnect(move || ..)`
    (~2304, ~4685), `disconnect_client()` (~2636, ~3221, ~3288),
    `on_connect(move |_| ..)` (~3402, compiles unchanged, check its body);
  - `server_core/server.rs` tests: `caller.disconnect_client()` (~1150);
  - `server_core/signals.rs` tests: `manager.on_disconnect()` (~799), and
    the client-message tests that call `manager.client_message(..)` and
    check the logged text (`a_client_message_without_a_callback_is_logged`
    ~848, `a_long_client_message_is_cut_in_the_log` ~883, and the
    registered-callback case around ~866 to 874), which now pass a
    `ClientInfo` and expect the address and role in the log line;
  - `server/file_transfer/tests.rs`: `server.on_connect(move |_| ..)`
    (~1362, compiles unchanged).
  Not affected: `CallbackHandle::detached(..).on_disconnect(..)` in
  `server/file_transfer.rs` (~394) and `server/request.rs` (~171) is the
  handle's cleanup hook (`server/callbacks.rs`), not the server event.
- **Users to update** (found with a search of `example/` and `tests/`; no
  example uses these callbacks or `disconnect_client`):
  - `tests/rust-integration/tests/server_events.rs`: `on_disconnect(|| ..)`
    -> `|_| ..`, `on_client_message(|_| ..)` -> `|_, _| ..`, and the expected
    error texts if the event names change;
  - `tests/generated-code-consumer/src/main.rs:164`:
    `server.on_connect(|_address: String| ())` -> `|_client: ClientInfo|`;
  - `tests/python/test_callbacks.py` (around lines 756 to 782): the
    `on_connect`, `on_disconnect` and `on_client_message` callbacks and their
    assertions;
  - `tests/python/test_lifecycle.py` (around lines 80 to 153): the
    connect-request tests also assert `role` and `description`;
  - `tests/generated-code-consumer/awkward.rs` (around line 222): the list of
    names the generated Python imports must not be shadowed by; add any name
    the generated module starts importing (none planned in this step).
  - `tests/rust-integration/src/bin/client-probe.rs` gains `--description`.
- **Change:** section 1.14 and the parts of it that do not need passives. In
  single-client mode `clients()` has at most one entry.
- **Tests:** unit: `clients()` before, during and after a connection, and
  `clients()` agreeing with `is_connected()` after `disconnect_client(None)`
  and after a failed initial synchronization (the `FailFirstSync` probe of
  `session.rs` `run_tests`); `disconnect_client(Some(stale))` does nothing,
  also with a `ClientInfo` kept across `stop` and `start` while a new client
  is connected (serials do not restart); `on_connect`/`on_disconnect`
  receive the same `ClientInfo` (`role == Active`, description from the
  client); `on_client_message` receives the sender and the text; without a
  callback the warning names address and role. Python: the files above plus
  `clients()`, `disconnect_client()` and `disconnect_client(info)`.
- **Checks:** all checks. No bench gate (no hot path); run latency once as a
  sanity check.
- **Docs:** rustdoc and Python docstrings (Google style, `AGENT.md` rule 4);
  README callback examples; the doc comments of the generated Rust
  forwarders. The generated Rust servers change through the generator and
  their `build.rs`; the generated Python bindings are not touched in this
  step (their `StateServer` forwards none of these methods).

### Step 5: `feat: track what each passive client still needs`

- **Files:** `server_core/passive/mod.rs` (new: `Hub`, `Mirror`,
  `PassiveConn`, `Entry`, `PassiveSync`, rules, lock order),
  `server_core/mod.rs`, `server_core/server.rs` (`Server::new` creates the
  hub from `AdmissionSettings::max_passive`, `register` hands out `Mirror`s,
  `finalize` installs `Hub::states/class`), every state core constructor and
  producer in `server_core/states/` (flag-only marking: `full`, `full_key`,
  `full_all_keys`; the running byte total of the keyed storages behind
  `KeyedSize`, and the keyed collapse rules of section 1.5), `PassiveSync` impls using the step-2 builders, including
  the keyed expansion of section 1.8 and the `DataMultiTake` cached-key
  expansion of section 1.12, `server_core/admission.rs` (`max_passive`
  field, not yet public).
- **Change:** sections 1.4 to 1.8 and 1.11, flag only: no bases, no queues,
  take states flag on cached changes, removals and resets. No connection uses
  it yet; `max_passive` is 0 everywhere outside tests.
- **Tests:** section 4 items 13 and 25 (flags only); unit tests per state
  kind with a test `PassiveConn` registered in
  a hub (no socket): a change sets the flag and the dirty bit and wakes once;
  a second change does not wake again; `PassiveSync::take` returns the
  snapshot and clears the entry; a change after the snapshot flags again;
  `Value` client writes dropped by "server wins" do not flag; keyed states
  flag only the changed key and snapshot a removed key as `Remove`; an `all`
  flag yields `Reset` alone and then one key per call in ascending order, with
  a key removed between expansion and its turn sent as `Remove`, a key added
  after the expansion sent once, and a `reset` in between restarting with
  `Reset`; key churn (section 4, test 25) collapses the entry to `all`;
  `hub: None` makes every `Mirror` call a no-op. A stress test
  (feature `server`, `--test-threads=1`): 8 producer threads on `Data`,
  `Image`, `ImageMulti` and `Value` while test passives register, take and
  leave in a loop for 2 s, with a watchdog that fails on a 10 s stall
  (deadlock) and a final check that every remaining passive's applied content
  equals the state.
- **Checks:** all checks. Benches 2 % with `hub: None` (the cost of the
  `Mirror` branches).
- **Docs:** module docs of `server_core/passive`; rustdoc on `Mirror`.

### Step 6: `feat: serve passive clients`

**First task, before `serve.rs` is written: prove risk R1.** A test in
`server_core/net/transport.rs` (`#[cfg(test)]`, and a TLS variant under
`#[cfg(feature = "tls")]` with a generated `TlsIdentity`): accept a real TCP
WebSocket connection through `SocketListener` on a two-worker multi-thread
runtime (built as `listen` builds it), complete the protocol handshake, move
the `Sink` and `SocketReader` to a `std::thread` running a current-thread
runtime with only `enable_time`, and check that:

- frames go both ways, including a 64 MiB burst to a client that reads
  slowly (the passive thread's sends wait and resume), while the server
  runtime's workers are kept busy by tasks that do CPU work in short slices
  and `tokio::task::yield_now().await` between them (tasks that never await
  would starve the server runtime's own I/O polling, and the test would then
  prove nothing about a server that works);
- pings and pongs keep `Activity` fresh during that burst;
- when the server runtime is shut down first (`shutdown_timeout`, as
  section 1.2 does at stop), the passive thread's pending `send_frame` and
  `next_frame` return an error or `None` within 1 s, without panic and
  without hanging;
- after a `send_frame` cancelled mid-frame, dropping the sink and the
  reader closes the TCP connection at once (the client sees the connection
  end), which is what the passive shutdown of section 1.7 relies on.

The maintainer's reviewer read tokio 1.54.1, tokio-tungstenite 0.30.0 and
tokio-rustls 0.26.6 and found that this works; the test stays, as the
executable form of that reading. If it fails anyway, step 6 is built on the
fallback of R1 from the start (socket tasks stay on the server runtime; the
passive thread builds frames and hands them over a channel of capacity one),
and section 1.7 is changed accordingly in the same pull request.

- **Files:** `server_core/passive/serve.rs`, `frames.rs` (new);
  `server_core/net/session.rs` (`Session` fields, `place`, `admit_passive`,
  stop handling, `reader`/`writer` unchanged for the active),
  `server_core/net/heartbeat.rs` (shared `unless_silent`, `next_ping`,
  `report_silent`), `server_core/passive/serve.rs` also holds the thread's
  drop guard, `server_core/server.rs` (`stop` closes passives, the
  server thread shuts its runtime down with `shutdown_timeout` and joins the
  passive threads, `disconnect_client` for passives, `update` repaints
  passives, `clients` lists them), `client/client.rs` (`run_session`
  attaches no transfer engine on a passive grant), `server_core/admission.rs` (`ClientPolicy::Passive`,
  `from_code(2)`), `server/options.rs` (`max_passive_clients`),
  `server/state_server.rs` (validation, docs), `python/pyserver.rs`
  (`max_passive_clients`, policy 2), `egui_states/server.py`
  (`ClientPolicy.Passive`, `max_passive_clients`), `egui_states/_core.pyi`,
  `build_scripts/python.rs` (generated `StateServer.__init__` kwarg and
  docstring), regenerated bindings, `crates/egui-states-bench/benches/
  passive.rs` (new) and its `Cargo.toml` entry, `bench_support.rs`
  (`stalled_passive`; re-exports `PassiveStats`), `server_core/passive/
  stats.rs` (`PassiveStats`, section 4), `tests/rust-integration/src/bin/
  client-probe.rs` (`--role passive`), `tests/rust-integration/src/fixture.rs`
  and `scenario_registry.rs` (passive scenarios).
- **Users to update:**
  - `server_core/admission.rs` tests: `python_codes_name_the_policies`
    (~138) gains code 2 for `ClientPolicy::Passive`;
  - `python/pyserver.rs` tests: the four positional
    `StateServerCore::new(None, None, None, Vec::new(), 1, 0, 5.0, false, None, None)`
    calls (~2461, ~2517, ~2617, ~2678) gain the `max_passive_clients`
    argument;
  - `tests/python/test_lifecycle.py` (around lines 47 to 55) iterates over
    every `ClientPolicy` with the default `max_passive_clients=0`;
    `ClientPolicy.Passive` now raises `ValueError` there, so that test passes
    `max_passive_clients=1` for `Passive` and gains the `ValueError` case;
  - `tests/python/test_codegen.py` (around lines 178 to 189): the generated
    signature gains `max_passive_clients: int`;
  - `tests/python/integration_server.py` (around lines 599 to 609): passive
    scenarios next to `busy-client`.
- **Showcase** (so the feature can be tried by hand):
  - `example/showcase/rust/main.rs`: `options.max_passive_clients = 4` and a
    `--max-passive N` argument; `example/showcase/rust/src/callbacks.rs`
    logs `on_connect`/`on_disconnect` with role and description;
  - `example/showcase/python/run.py`: `StatesServer(..., max_passive_clients=4)`
    and the same logging callbacks;
  - `example/showcase/gui-core/src/app.rs`: the top panel gets a "Connect as
    viewer" button next to the connect button (`connect_as(Role::Passive)`),
    a label with `client.role()` once connected, and the central panel's
    content inside `ui.add_enabled_ui(client.role() == Role::Active, ..)`;
  - `example/showcase/gui/main.rs`: `.description("showcase (native)")`, and
    `"showcase (browser)"` on wasm;
  - `example/showcase/README.md`: how to open a viewer next to the operator;
  - `example_smoke_tests` (`example/tests/rust/src/lib.rs`,
    `example/tests/rust/tests/smoke.rs`): a showcase scenario that connects
    an active and a passive client, checks the passive's granted role, that a
    server set reaches it, and that its writes are dropped;
    `example/tests/python/test_smoke.py` and `test_entrypoints.py` keep
    passing with the new `run.py` arguments.
- **Change:** sections 1.2, 1.3, 1.7, 1.12 (flag part), 1.13, 1.14. Passives
  get snapshots only; non-cached takes do not reach them yet (documented as
  such until step 7).
- **Tests:** section 4 items 1 to 3, 6 to 9, 11, 12, 16, 20 to 24, 26 and
  27.
  Rust integration:
  an active and two passive real clients over TCP with the shared test
  states: roles granted, passive writes blocked locally, every state kind
  converges on passives, `ClientPolicy::Passive` grants passive to a second
  active, `Full` at the limit, TLS (`--features tls`) with one passive.
  Python (`tests/python/test_multi_client.py`, new, using `client-probe`):
  `max_passive_clients`, `clients()` order, `ClientInfo.role`, `on_connect`
  and `on_disconnect` for passives, `on_client_message` from a passive,
  `disconnect_client(passive)`, `ClientPolicy.Passive` with
  `max_passive_clients=0` raises `ValueError`, server stop with passives.
- **Checks:** all checks; `showcase_gui` must still build for wasm. Benches
  2 % for single-client mode; the new `passive` bench (section 4) recorded as
  the first numbers for the 10 % and "slow passive" limits; report them and
  revisit the provisional limits with the maintainer.
- **Docs:** README: replace "One client at a time" with a "Clients and
  viewers" section (policy table, `max_passive_clients`, `connect_as`,
  `role()`, disabling widgets on a passive client, what a passive receives,
  one thread per viewer); `docs/architecture.md`: new section "Passive
  clients" (seat and registry, entries, the passive thread, lock order, why
  "server wins" is untouched), "Admitting a client" updated; Python
  docstrings; generated bindings regenerated (see "What green means").

### Step 7: `feat: share bulk sets and queue partial updates and takes for passive clients`

- **Files:** `server_core/passive/mod.rs` (`base`, `base_key`, `update`,
  `update_key`, `take`, `take_control`, limits, `Update`, `share`,
  `share_parts`, `active_messages`), `server_core/states/header.rs`
  (`HeaderType::is_complete`), `server_core/states/image/single.rs`
  (`set_image`, `set_all_image`, `update_image` with `share_parts`,
  `set_header`), `image/multi.rs` (per-key set, fill, update with
  `share_parts`, and header), `data.rs` (`Data::set/add/replace/remove/
  set_header`, `DataMulti` equivalents), `data_take.rs` (`DataTake::set`,
  `DataMultiTake::set/remove_index/reset`), `value.rs`
  (`ValueTakeCore::set`), `bench_support.rs`.
- **Change:** sections 1.9 (sharing, split updates, header-only changes),
  1.10 and 1.12 in full: these producers encode before any lock when
  `wants_encoding()`, give passives a base, an update, a take or a take
  control under the storage lock, and hand the same `Bytes` to the active
  path as `SenderData::Shared`. Clears, resets and removals of `Data`,
  `DataMulti` and `ImageMulti` keep `full()`. Decide `UPDATE_QUEUE_LIMIT`
  and `TAKE_QUEUE_LEN` from the bench (section 2 point 1).
- **Tests:** section 4 items 4, 5, 10, 13 (with bases and queues), 14 to 19,
  25 (with queues) and 28;
  unit: queue overflow by
  count and by queue bytes (a base's own bytes do not count) switches to
  `full` and drops a pending base; below `QUEUE_BYTES_FLOOR` a small state
  keeps queueing; a pending base larger than twice the shrunken state's
  limit is dropped by the next update (`Data::set` of 8 MiB, then a
  `remove` down to 4 KiB on a gated passive); a keyed entry collapses to
  `all` when its queues together reach the state's limit; a set gives a base that clears the flag and the queue; a
  newer set replaces a pending base; updates after a base are sent after it,
  in order; an update while flagged is dropped and the snapshot contains it;
  an incomplete `Data` set (header type, no header) and a `force` image
  update without a known header fall back to `full`; the active client and a
  passive receive identical bytes for a set and an update (pointer equality
  of the `Bytes`); a gray image updated with an RGBA strip set and
  `max_lines = 1`: the active client gets one strip per acknowledgement, the
  passive gets one queue entry and converges to the same pixels without a
  fallback; the take queue drops the oldest take by count and by bytes,
  keeps controls and a single take larger than 64 MiB, drains leading
  controls in one turn (a lone `remove_index` is sent without a take behind
  it), and flags only after `TAKE_CONTROL_LIMIT` controls; a burst of 65
  removals on a passive that keeps up does not resend a cached take it
  already received; a pending cached key that an uncached set removed from
  the cache is skipped; a blocking `ValueTake` set with a passive
  registered and the active client not taking returns for the passive
  without waiting; in a passive-only server a set and an update are encoded
  once and reach the passive.
- **Checks:** all checks. Benches 2 % single-client; `passive` keep-up within
  10 % of single, slow within noise of keep-up.
- **Docs:** `docs/architecture.md` "Passive clients" (bases, queues, limits,
  takes, ordering of section 1.17); README note that viewers see every update
  on a fast link.

### Step 8: `feat: queue single-item vec and map changes for passive clients`

- **Files:** `server_core/states/vec.rs`, `map.rs` (running byte totals,
  per-item `mirror.update` under the write lock with the item message frozen
  into `Bytes` and sent to the active client as `Shared`),
  `server_core/passive/mod.rs`; `docs/architecture.md`, README; delete
  `docs/multi-client.md` and `docs/multi-client-plan.md` after moving what
  remains of them into the architecture guide.
- **Tests:** a passive that keeps up receives item messages, not whole lists;
  overflow and a whole `set` fall back to `full`; remove/insert order kept.
- **Checks:** all checks. Benches 2 % single-client (`burst` has
  `static x16`; add a `vec item` case if missing); `passive` keep-up with a
  vec-heavy case.
- **Docs:** as listed; the design's status line moves into the architecture
  guide.

## 4. Test and bench plan

### Benches (`crates/egui-states-bench/benches/passive.rs`, step 6)

Server and clients as in `latency.rs` and `burst.rs`, on loopback and, like
them, optionally through `relay` links (`EGUI_PASSIVE_LINKS`).

| Case | Server | Clients |
|---|---|---|
| `single` | `max_passive_clients=0` | active only (reference) |
| `multi idle` | `max_passive_clients=4` | active only (hub present, no passives) |
| `keep up x1`, `x3` | `max_passive_clients=4` | active + 1 or 3 passive `Client`s on loopback |
| `slow` | `max_passive_clients=4` | active + 1 passive through `relay(port, Link { rate: 2 Mbit/s, delay: 20 ms })` |
| `stalled` | `max_passive_clients=4`, `heartbeat_timeout=None` | active + 1 `bench_support::stalled_passive`: completes the handshake as passive, reads the initial sync, then never reads again (its socket buffers fill) |
| `keep up x1, no heartbeat` | `max_passive_clients=4`, `heartbeat_timeout=None` | as `keep up x1`; the reference for `stalled` |

The stalled passive stops answering pings too, so with the default 20 s
heartbeat the server would drop it and the rest of the case would measure an
idle hub; hence the heartbeat is off in `stalled` and in its reference.
After every workload, every case asserts `server.clients().len()` equals the
number of clients it connected, so a dropped viewer fails the bench instead
of flattering it.

Workloads, each run in every case: the `latency.rs` idle round trip
(active `Value` -> server callback -> `Static`), the `burst.rs` `value x1`
and `static x16` bursts, a `Data` add burst (1 KiB adds), an image update
stream (4 MiB image, 64-line updates as fast as the active client
acknowledges), and an image set stream (4 MiB sets, 30 per second; from step
7 these are shared bases). Reported: active-client numbers (the limits apply
to these), passive time to reach the final state, fallback count, and peak
queued bytes per passive (the last two from `PassiveStats`).

**`PassiveStats`** (`server_core/passive/stats.rs`, step 6) counts, per hub:
fallbacks to a snapshot by reason (overflow by count, by bytes, stale base,
keyed collapse, control limit, encoding gap), the peak of pending bytes per
entry, and the peak of bytes in flight on a passive thread (the unit being
written). It is compiled under `#[cfg(any(test, feature = "bench"))]`, so
the unit tests of `cargo test` (any configuration with `server` or `python`)
read it directly, and `bench_support` (feature `bench`) re-exports it for the
benches; release builds without `bench` contain no counter.

Limits (design, provisional): `single` within 2 % of the parent commit;
`keep up` within 10 % of `single`; `slow` no measurable change against
`keep up x1`, `stalled` none against `keep up x1, no heartbeat` (medians
within the run-to-run spread).

### Dedicated race and ordering tests

Memory transport (`server_core/net/transport.rs` `memory`) unless noted.
Slow passives are simulated with a test `FrameSink` whose `send_frame`
waits on a semaphore the test releases (`GatedSink`, new in `session.rs`
`run_tests`), so a test controls exactly when the passive's writes complete.

1. **Join during a burst:** (step 6) an active client and a producer thread setting a
   `Value` and adding to a `Data` in a loop; a passive joins mid-burst. The
   active client receives every value in order (existing burst assertion);
   the passive ends on the final value and data; no `Data` add is applied
   twice (the passive's buffer equals the server's).
2. **Active replaced while passives stay:** (step 6) `Replace`; two passives keep their
   connections (no close frame), keep receiving, and get no extra
   `on_connect`/`on_disconnect`; the old active gets 4005.
3. **Active leaves, passives stay; passive-only server:** (step 6) after the active
   leaves, a `Data.set(wait=True)` and a blocking take return at once,
   `Query.ask` returns `NotConnected`, `Download.send` fails, and passives get
   every change.
4. **Queue overflow switches to a snapshot** (step 7): with the passive gated,
   push `UPDATE_QUEUE_LIMIT + 1` image updates; on release the passive gets
   one snapshot, not the updates; the same by queue bytes; the same after a
   base, which is dropped with the queue.
5. **A set replaces the queue** (step 7): updates, then a set; the passive
   gets only the set's shared base, then the updates made after it.
6. **Passive leaving mid-send:** (step 6) gate the passive inside a large frame, drop
   its client; the thread ends, `hub.count` drops, `on_disconnect(passive)`
   runs once, the active client's pending `Value` change queued in signals
   before is still delivered (no `signals.reset()`), and the active
   connection never paused.
7. **Server stop with passives:** (step 6) an active and two passives get 4007; a third
   passive gated mid-frame is dropped without a close frame; `stop` returns
   within the bound of section 1.2; every passive's `on_disconnect` is queued
   before `stop` returns; `start` again admits passives from an empty
   registry and no late `on_disconnect` of the old ones arrives after it.
8. **`disconnect_client(passive)`** (step 6) closes only that passive with 4006;
   `disconnect_client(None)` closes only the active one.
9. **Writes from a passive** (step 6) (`Value`, `Signal`, `Ack`, `Request`, transfer
   frames sent raw) are dropped; the first of each kind is one warning naming
   the address, repeats are debug only; server state and active client
   unaffected.
10. **Slow passive does not slow anyone** (step 7): a gated passive never
    released, a second passive and the active client receive a 1000-update
    image stream with active latency within the ungated run's spread; the
    gated passive's pending bytes stay within the bound of section 1.4.
11. **Placement table:** (step 6) `place()` unit-tested for every row of section 1.2,
    including approved active with policy `Reject` and approved passive at
    the limit.
12. **Repaint:** (step 6) `server.update(0.5)` reaches every passive as `Update(0.5)`;
    with several updates pending, one `Update` with the smallest duration.
13. **Lock-order stress** (step 5 test, repeated in step 7 with bases and
    queues).
14. **Ordering per key** (step 7, section 1.17): two producer threads on the
    same `Data` key alternate `add`s while a gated passive and the active
    client watch; both end with the server's buffer, and the passive's
    received sequence of adds equals the storage's (recorded under the
    storage lock by a `#[cfg(test)]` hook in `Data`). The same for two keys of a `DataMulti`, where
    only the per-key order is asserted.
15. **Newer set during a base in flight** (step 7): gate the passive in the
    middle of writing a base of set A, set B and then C; on release the
    passive finishes A, then gets C (B skipped); pending bytes never exceed
    the bound.
16. **Keyed join without holding the collection** (step 6, repeated in 7):
    an `ImageMulti` with 20 keys of 1 MiB and a gated passive joining; the
    passive thread never holds more than one key's encoding (asserted through
    `PassiveStats`' peak of bytes in flight), and the passive ends with
    all 20 images.
17. **Encoding gap, bulk set** (step 7): a test hook between
    `wants_encoding()` and the storage lock of `Data::set` (a `#[cfg(test)]`
    barrier); no passive registered when the producer checks, then a passive
    joins and completes its first snapshot of that `Data`, then the producer
    stores and calls `base(None, _)`. The passive ends with the new content (the
    flag makes it take a second snapshot).
18. **Encoding gap, cached take** (step 7): the same with
    `DataTake::set(.., cache = true)` and `take(0, None, cached = true)`: the
    passive receives the cached take once, through the snapshot.
19. **Take entry ordering** (step 7): a `DataMultiTake` with cached key 1 and
    a gated passive joining; before its first turn
    `set(1, V1, cache = true)`; after the turn `set(1, V2, cache = true)`,
    `set(2, W, cache = false)`, `remove_index(1)`, then later `reset()` and
    `set(3, X, cache = true)`. On release the passive receives V1 exactly
    once (from the snapshot), V2 and W in order, key 1 is absent after the
    removal, key 2's W arrives, the `Reset` clears everything queued before
    it, and the passive ends holding only X, as the server's cache does. The
    same sequence for `DataTake` without the keyed parts.
20. **Stalled passive at stop and disconnect** (step 6): heartbeat off, a
    passive whose sink blocks forever inside a frame; `disconnect_client(it)`
    returns at once and the passive is gone from `clients()` well within
    `PASSIVE_CLOSE_TIMEOUT`; with a second such passive, `stop()` returns
    within the bound of section 1.2 and that passive's `on_disconnect` is
    queued before `stop` returns.
21. **`connect_as` while connected, across a reconnect** (step 3 unit, step 6
    integration): an active client with `Reconnect` calls
    `connect_as(Role::Passive)` while connected; the server then drops the
    connection (`ConnectionLost`); the automatic reconnect asks for `Active`
    and is granted `Active`.
22. **Passive client after its disconnect** (step 6 integration): a client
    granted `Passive` loses its connection; while disconnected,
    `Value::set` changes nothing locally, `Request::send` ends in
    `Failed(RequestError::Passive)` and `Upload::send_bytes` fails with
    `TransferError::Passive`.
23. **Pings during a long bulk unit** (step 6): heartbeat timeout 400 ms
    (`TEST_HEARTBEAT` of `session.rs` `run_tests`), a passive whose
    `GatedSink` releases one frame every 100 ms and whose test client answers
    every ping, and a `Data` set whose snapshot is 20 chunks (about 2 s, five
    times the timeout). The passive stays connected, receives the whole
    `Data`, and a ping went out between consecutive chunks. The same client
    that stops answering pings is dropped after the timeout.
24. **`stop()` racing `admit_passive()`** (step 6): a `#[cfg(test)]` hook in
    the run loop holds a passive `ClientReady` after `place()` until the test
    has called `Server::stop` far enough that its first `close_all` returned;
    then the admission proceeds. The late passive still gets 4007, `stop`
    returns within the bound of section 1.2 on the in-memory transport, and
    its `on_disconnect` is queued before `stop` returns. A second variant
    stalls the late passive's sink before its first frame (`Role`): it is
    stopped and dropped the same way.
25. **Key churn** (step 5 flags, step 7 queues): an `ImageMulti` and a
    `DataMulti` with a gated passive; the producer runs `set(k)` and
    `remove_index(k - 10)` for k up to 100 000. The passive's entry never
    holds more than 2 × 10 + 16 keys (collapsing to `all` when it would),
    and on release the passive receives one `Reset` and the 10 present keys
    within a few dozen turns, ending equal to the server.
26. **A panicking passive thread** (step 6): a `#[cfg(test)]` fault hook
    panics inside `serve` on the passive's first turn. `clients()` no longer
    lists it, its `on_disconnect` is queued once, the active client and a
    second passive are unaffected, and `stop` returns promptly and logs the
    panic when it joins the thread.
27. **Callback order of a passive that ends at once** (step 6): three variants, each with an `on_connect` and an
    `on_disconnect` callback recording their order: the peer closes right
    after its handshake; `stop` is called while the run loop holds the
    passive (the hook of test 24) so its `stop` is set before the thread
    runs; a `#[cfg(test)]` fault hook makes the runtime build fail. Each
    time `on_connect(info)` is delivered exactly once and before
    `on_disconnect(info)`, which is delivered exactly once. Two passives
    admitted back to back get their `on_connect` in admission order. A
    fourth variant injects a spawn failure (`admit_passive` spawns through a
    function a `#[cfg(test)]` hook can replace): the client gets 4006, the
    hub is empty, and neither callback is delivered.
28. **Encoding gap, take controls** (step 7): the
    barrier of test 17 in `DataMultiTake::remove_index` and in `reset`; no
    passive when the producer checks `wants_encoding()`, then a passive joins
    and snapshots cached key 1, then the producer removes key 1 (or resets)
    and calls `take_control(_, None)`. The passive ends without key 1 (or
    empty), through the flag's new snapshot.

## 5. Risks

- **R1: polling sockets from another runtime.** The passive thread polls a
  socket registered with the server runtime's I/O driver. Tokio supports
  this while the driver runs (the reviewer confirmed it from the sources of
  tokio 1.54.1, tokio-tungstenite 0.30.0 and tokio-rustls 0.26.6, including
  an error, not a panic or hang, when the runtime is dropped), and the
  behaviour after the server runtime is shut down decides how server stop
  works. Detect: the first task of step 6 (real TCP and TLS, server workers
  busy with yielding tasks, server runtime shut down first). Limit: if it
  fails, step 6 is built on the fallback from
  the start: the socket's read and write tasks stay on the server runtime and
  the passive thread builds the frames (encoding, snapshots, batching) and
  hands them over a channel of capacity one, so backpressure still stops the
  passive thread and not the producers. TLS encryption then runs on the
  server workers, which the `passive` bench must show acceptable.
- **R2: snapshot copies under the storage lock.** With bulk sets sharing
  their encoding (section 1.10), a snapshot of a large `Image` or `Data` is
  built only on join (one key at a time for keyed states), after an
  overflow, for encodings that need stored data (incomplete sets, `force`
  updates without a known header), in the encoding gap of section 1.5, and
  for clears, resets and removals (whose snapshots are small). Each such
  snapshot holds the storage read lock for a memory copy of the state or
  key, which delays the producer's next store; its duration is the copy, not
  the passive's link, and the entry mutex is not held during it (section
  1.7). Joins of large states and bursts of updates that overflow remain.
  Detect: `keep up x3` with the image update and set workloads, and the
  fallback counter. Limit: a larger `UPDATE_QUEUE_LIMIT` for bulk states if
  overflows dominate.
- **R3: single-client regression.** The enum container (step 1), the builder
  split (step 2), the role message (step 3), the `Mirror` branches (step 5).
  Detect: the 2 % gate in each of these steps. Limit: the fallback of section
  1.9; `Mirror` calls are `#[inline]` on `hub: None`.
- **R4: marking cost with passives** (hub read lock, entry locks, `Arc`
  clones) eats the 10 % budget. Detect: `keep up x3` and `multi idle`. Limit:
  section 2 point 3 (snapshot list), and a cheaper `count` check.
- **R5: deadlocks.** New nested locks on the producer path. Limit: the strict
  order of section 1.6, no passive code on scheduler locks (finding 6),
  debug assertions, the step 5 and 7 stress tests with a watchdog.
- **R6: active bookkeeping touched by passive teardown** (`signals.reset`,
  acknowledgement, query and request resets). Detect: test 6. Limit: the
  passive thread shares no teardown code with `writer`.
- **R7: memory.** Bases and queued updates keep `Bytes` alive after the
  active client sent them, and a passive mid-send keeps an older base until
  it is written: 3 max(S, F) plus the unit in flight per passive and whole
  or keyed state (F = `QUEUE_BYTES_FLOOR`, checked over a keyed entry as a
  whole), O(n) key entries for a keyed state of n keys, 64 MiB (or one
  larger newest take) plus 4096 small controls per take state (section
  1.4). A shrunken state drops its stale base. Detect: peak pending bytes in
  the `slow` and `stalled` cases; tests 10, 15, 16, 19 and 25.
  Limit: the byte rules; document the bound in the README next to
  `max_passive_clients`.
- **R8: a client write path missed on the passive client** shows a local
  change that never reaches the server. Limit: the send filter stops the
  messages anyway; the handle table test covers every row; the server drops
  and warns as a second line.
- **R9: one OS thread and one runtime per passive.** Bounded by
  `max_passive_clients`; a failed spawn refuses the client with 4006.
  Document the cost in the README.
- **R10: viewer noise.** A passive UI that does not take values reports
  `ValueTake` overflows through `on_client_message`, and a hostile passive
  could send many messages. Limit: dropped writes warn once per kind and
  connection; error reports still go through `MAX_CLIENT_MESSAGE` cutting and
  now name their sender.
- **R11: connect requests are decided one at a time for every role.** Many
  reconnecting viewers can delay the operator's request. Limit: document;
  viewers reconnect with `busy_delay` after `Full`.
- **R12: heartbeat on slow links.** A ping queued behind a long write may
  reach a slow passive after the timeout, as for the active client today.
  Same behaviour, documented in the README's lost-connection section.

## 6. Questions for the maintainer

None are open. The last one (a separate close code for a too-long
description) was answered no: the server keeps 4004 with its reason text as
the second line behind the client-side check.

## 7. Found while re-reading, outside the reviewer's list

1. **`server.stop()` can wait for a stuck active client today, and still
   will.** The active `writer` (`server_core/net/session.rs`) races a send
   only against the heartbeat (`unless_silent`), not against a stop signal,
   and `run` awaits the writer (`handler.await`) after the stop event. With
   an active client that stopped reading, `stop` therefore waits up to the
   heartbeat timeout (20 s by default) and forever with the heartbeat off.
   This is pre-existing and on the active path, which this plan leaves as it
   is (requirement 2); the stop bound of section 1.2 covers the passive part
   only. It deserves its own fix (the same rule as section 1.7: race the send
   against the stop, drop the socket after an interrupted send), as a
   separate `fix:` pull request, measured with the 2 % gate.
2. **`DataMultiTake` had the same whole-collection problem as change 1 of
   the previous review**: its join snapshot was `Reset` plus every cached
   key in one unit. Section 1.12 now expands it like the keyed states: the
   `Reset`, then one cached key per turn.
3. **Take controls were unbounded.** A producer calling `remove_index` in a
   loop would grow a slow passive's queue without a take ever being dropped.
   `TAKE_CONTROL_LIMIT` (section 1.12) turns a long run of controls into the
   flag, which starts a new round (and so resends the cached takes); the
   limit is 4096 so that only a slow or stalled passive reaches it.
4. **Both `payload_len` matches need the new variants**:
   `ClientHeader::payload_len` (`protocol/server_side.rs`) must return the
   description length of `Join(_, len)`, or the server would read the
   description as the next message; `ServerHeader::payload_len`
   (`protocol/client_side.rs`) returns 0 for `Role`. Both matches are
   exhaustive, so the compiler finds them, but the `Join` length is a
   correctness point, not only a missing arm. Added to step 3.
