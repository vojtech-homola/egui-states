# Multi-client: refactor report & synchronization overview

Updated 2026-12-07. Records the state of branch `feat/multi-client` (PR [#95](https://github.com/vojtech-homola/egui-states/pull/95)) after the passive-client architecture refactor, benchmark results, and a complete visual reference of how all synchronization mechanisms currently work.

- Design: [multi-client.md](multi-client.md)
- Plan: [multi-client-plan.md](multi-client-plan.md)
- Maintainer reference: [architecture.md](architecture.md)

Like [multi-client.md](multi-client.md) and [multi-client-plan.md](multi-client-plan.md), the temporary PR-status sections are meant to be cleaned up once the feature lands (the synchronization diagrams can be kept or folded into [architecture.md](architecture.md)).

---

## 1. Refactor Summary & Goals vs. Outcomes

Following the three initial review rounds (`179411b..20270a2`), the passive synchronization layer was refactored from `O(N)` per-connection `EntryCell` fan-out + 1 OS thread per viewer to **O(1) shared per-state versioned slots + shared snapshot cache + one dedicated single-worker passive runtime**.

1. **Single-client mode (`max_passive_clients == 0`) — no regression**
   - `Mirror` shrunk to **8 bytes** (`Option<Arc<MirrorTarget>>`, `None` fast-path no-op).
   - `StackVec<32>` length shrunk from `usize` to `u8`, and `SenderData` was flattened to `{ Stack(StackVec<32>), Heap(Vec<u8>), Shared(Bytes) }` (**40 bytes**, single discriminant check).
   - Passive clients skip ack allocation (`MessageSender::send_ack` / `send_ack_key`).
   - Loopback `burst` bench (`EGUI_BURST_LINKS=0`): `static x1` **2.397 ms** (8.34M msg/s), `vec item` **2.659 ms** (7.52M msg/s), `client x1` **3.201 ms** (6.25M msg/s), `round trip idle` **0.063 ms**, `round trip stream` **0.057 ms**.
2. **Multi-client active-client overhead — flat for 1–3 viewers, minimal at 12–20**
   - `keep up x1` / `keep up x3`: matches `single` across all workloads.
   - `keep up x12` / `keep up x20`: minimal active-client impact even when fanning out 4 MiB frames at 30 Hz across 20 viewers (80 MiB/tick).
   - `slow` and `stalled` viewers: **zero impact** on the active client; `slow` catches up cleanly after bursts.
3. **Passive smoothness & convergence — including active-client `Value` edits**
   - `0 ms` wake latency after idle, `0 ms` between multi-unit chunks (keyed/take drains), `4 ms` (`PACE`, 250 Hz) coalescing between completed turns.
   - All viewers converge within **0.0–6.1 ms** (`x1`–`x3`) and **2.3–13.9 ms** (`x20`), including `client val` bursts from the active client.
   - Resolved earlier caveat: a contended bulk state no longer delays sibling states by 5 ms per turn (all passive storage locks are now non-blocking `try_read` / `try_lock` with per-state 5 ms retry deadlines).

### Key Code Changes

- **O(1) shared versioned slots + private viewer cursors:** Replaced per-connection `EntryCell` fan-out (`entry.rs`, removed) with one cache-line-padded `StateSlot` per state in [`slot.rs`](../crates/egui-states/src/server_core/passive/slot.rs) and [`mod.rs`](../crates/egui-states/src/server_core/passive/mod.rs). Producers never lock `Hub::conns`; `Value` / `ValueStatic` only bump an atomic sequence, and `VecState` / `MapState` switch to lock-free bumps once unread items exceed `ITEM_QUEUE_LIMIT` (4).
- **Shared snapshot cache:** Snapshots encoded by one viewer in [`take.rs`](../crates/egui-states/src/server_core/passive/take.rs) are cached in `StateSlot` so sibling viewers reuse identical `Arc<[(Bytes, bool)]>` without touching storage or re-encoding; caches are cleared when the last passive disconnects.
- **Dedicated single-worker passive runtime + non-blocking retries:** Replaced 1 OS thread + runtime per viewer with one shared `StatesPassive` Tokio runtime ([`server.rs`](../crates/egui-states/src/server_core/server.rs), [`session.rs`](../crates/egui-states/src/server_core/net/session.rs), [`serve.rs`](../crates/egui-states/src/server_core/passive/serve.rs)).
- **Benchmarks & docs:** Added `client val`, `keep up x12`, and `keep up x20` to [`passive.rs`](../crates/egui-states-bench/benches/passive.rs) and updated [`options.rs`](../crates/egui-states/src/server/options.rs) and [architecture.md](architecture.md).

---

## 2. Benchmark Results (Loopback)

`EGUI_PASSIVE_REPEATS=3 EGUI_PASSIVE_LINKS=0`, active-client median (ms, lower is better):

| Workload | `single` | `multi idle` | `keep up x1` | `keep up x3` | `keep up x12` | `keep up x20` | PR #95 `x20` (before) | Speedup (`x20`) | `slow` | `stalled` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `round trip` | 0.088 | 0.069 | 0.089 | 0.088 | 0.088 | **0.079** | 0.079 | — | 0.076 | 0.086 |
| `value x1` | 5.013 | 3.845 | 3.942 | 3.473 | 4.917 | **5.619** | 6.630 | 1.18× | 5.328 | 4.608 |
| `client val` | 1.125 | 0.552 | 0.534 | 0.555 | 1.148 | **1.226** | 3.230 | **2.63×** | 1.081 | 0.559 |
| `static x16` | 4.123 | 2.071 | 2.107 | 2.139 | 4.076 | **4.066** | 6.380 | **1.57×** | 4.033 | 2.121 |
| `vec items` | 4.135 | 2.624 | 2.672 | 2.733 | 2.749 | **5.454** | 10.090 | **1.85×** | 4.415 | 2.739 |
| `data adds` | 79.655 | 78.760 | 81.210 | 77.715 | 87.054 | **86.291** | 158.500 | **1.84×** | 75.734 | 73.044 |
| `updates` | 19.968 | 21.174 | 21.716 | 22.574 | 22.783 | **23.730** | 70.200 | **2.96×** | 20.625 | 20.361 |
| `sets` (4 MiB @ 30 Hz) | 1.889 | 1.848 | 2.090 | 2.126 | 2.493 | **2.401** | 13.470 | **5.61×** | 1.812 | 1.813 |
| Snapshots built | — | 0 | 646 | 727 | 1,199 | **1,804** | 252,074 | **140× fewer** | 44 | 592 |
| Peak in-flight / pending | — | 0 / 0 | 4.0 / 4.0 MiB | 4.0 / 4.0 MiB | 4.0 / 4.0 MiB | **4.0 / 4.0 MiB** | O(N) | **O(1) flat** | 4.0 / 4.0 MiB | 4.0 / 4.0 MiB |

### Verification

- `cargo fmt --all --check` & `RUSTDOCFLAGS="-D warnings" cargo doc`: pass
- Full CI `cargo clippy --locked ... -- -D warnings` matrix (default, server-only, `rfd`, `tls`, `python`, `egui_states_bench`): pass
- `cargo check --locked --target wasm32-unknown-unknown` (default & `tls`): pass
- Rust test suites: default workspace (764 unit + 46 macro + 32 integration + 20 doctests), client defaults (281 unit + 16 doctests), server-only, server + TLS (784 tests), `example_smoke_tests` (3 tests): all pass
- Python test suite (`pytest tests/python example/tests/python`, Python 3.15t): 297 passed

---

## 3. Synchronization Mechanisms Overview

### 3.1 High-Level Two-Path Architecture

A server serves **at most one active client** ("the seat") and **0 to `max_passive_clients` passive clients** ("viewers") over completely decoupled pipelines on separate Tokio runtimes ([`server.rs`](../crates/egui-states/src/server_core/server.rs)):

```mermaid
flowchart LR
    subgraph Producers["Server Producers (Rust / Python threads)"]
        S1["State::set / add / update / take"]
    end

    subgraph Storage["State Core (per state)"]
        LOCK["Storage RwLock / Mutex"]
        MIRROR["Mirror (8 B: Option<Arc<MirrorTarget>>)"]
    end

    subgraph ActiveRT["Main Server Runtime (StatesServer, 2 workers)"]
        Q["MessageSender\n(Normal / Low-Priority / Transfer lanes)"]
        W["Active Writer\n(batching, 512 KiB chunking, LaneMark window)"]
        R["Active Reader\n(Ack, AckKey, Value edits, Signals, Requests, Queries)"]
    end

    subgraph HubBox["Passive Hub (only if max_passive_clients > 0)"]
        SLOTS["StateSlot[0..M]\n(seq AtomicU64 + shared journal / snapshot cache)"]
        WAKE["Hub::wake (Notify + waiters AtomicUsize)"]
    end

    subgraph PassiveRT["Dedicated Passive Runtime (StatesPassive, 1 worker)"]
        T1["Viewer Task 1\n(private Vec<Cursor> + retry_at)"]
        T2["Viewer Task 2\n(private Vec<Cursor> + retry_at)"]
        TN["Viewer Task N\n(private Vec<Cursor> + retry_at)"]
    end

    S1 --> LOCK
    LOCK -->|"Active connected\n(encode once if passives > 0)"| Q
    LOCK -->|"O(1) mark\n(no Hub::conns lock)"| MIRROR
    MIRROR --> SLOTS
    MIRROR -.->|"if waiters > 0"| WAKE

    Q --> W -->|"WebSocket"| AC["Active Client"]
    AC -->|"Acks & Writes"| R --> LOCK

    WAKE -.-> T1 & T2 & TN
    T1 & T2 & TN -->|"try_read / cache hit\n(lock-free or shared Bytes)"| SLOTS
    T1 & T2 & TN -.->|"cache miss only:\nnon-blocking try_read()"| LOCK
    T1 -->|"WebSocket"| P1["Passive 1"]
    T2 -->|"WebSocket"| P2["Passive 2"]
    TN -->|"WebSocket"| PN["Passive N"]
```

- **Single-client mode (`max_passive_clients == 0`):** `Hub` and `StatesPassive` are never created, `Mirror` is `None`, and `SenderData` only ever uses owned `Stack`/`Heap` variants ([`sender.rs`](../crates/egui-states/src/server_core/net/sender.rs)).
- **Multi-client mode (`max_passive_clients > 0`):** The active client stays isolated from slow or stalled viewers; viewers never touch active queues or ack schedulers.

### 3.2 Connection Admission & Initial Synchronization

Implemented in [`session.rs`](../crates/egui-states/src/server_core/net/session.rs):

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Server Run Loop (session.rs)
    participant P as Passive Task (StatesPassive)

    C->>S: WebSocket Upgrade (Origin check + optional TLS)
    C->>S: Handshake(version, token, app_version) + Join(wanted_role, desc)
    opt on_connect_request callback registered
        S-->>C: ConnectPending(timeout)
        Note over S: Serialized approval queue (one at a time)
    end
    Note over S: Decide final role via ClientPolicy<br/>(Replace / Reject / Passive) & max_passive_clients

    alt Granted Active
        S->>S: Close old active (4005) if Replace, clear queues, reset acks
        S-->>C: Frame 1: Role(Active) + TransferLimits + Heartbeat
        S->>S: Call SyncTrait::sync() on every state (current snapshot only)
        S-->>C: Initial state messages (Normal / Low-Priority lanes)
        C-->>S: Ack / AckKey (releases pending sync markers)
    else Granted Passive
        S->>S: Hub::join() under Hub::conns write lock
        S->>P: Spawn serve_task on StatesPassive runtime
        P-->>C: Frame 1: Role(Passive) + Heartbeat
        Note over P: All Cursors start at 0 (< slot.seq = 1)<br/>Normal turn loop streams initial snapshots automatically
        P-->>C: Small states first, then Bulk/Keyed (1 unit/key per turn)
    end
```

Passive clients have no separate initial-sync code path: every `StateSlot::seq` starts at `1` and every new viewer's `Cursor` starts at `0`, unifying initial join, overflow recovery, and reset handling.

---

### 3.3 Active-Client Synchronization

#### Priority Lanes, Framing, and Chunking

The active writer ([`sender.rs`](../crates/egui-states/src/server_core/net/sender.rs), [`transfer.rs`](../crates/egui-states/src/server_core/transfer.rs)) multiplexes three queues onto one WebSocket:

```text
  ┌─────────────────────────────────────────────────────────────────────┐
  │ 1. NORMAL LANE  (Value, Static, Vec, Map, normal Data/Image, Query, │
  │                  Request answers, ValueTake, Repaint)               │
  │    • Small messages merged: up to 256 msgs or ~512 KiB per WS frame │
  │    • Messages > 64 KiB (or Start/Batch chunks) sent solo            │
  │    • Yields 1 turn to lower lanes after 8 consecutive normal frames │
  └───────────────────────────────┬─────────────────────────────────────┘
                                  │ (when Normal is idle, or every 8th frame)
  ┌───────────────────────────────▼─────────────────────────────────────┐
  │ 2. LOW-PRIORITY LANE  (#[state(low_priority)] bulk states)          │
  │    • Windowed flow control: appends LaneMark after frames           │
  │    • Pauses when unanswered bytes >= TransferProfile window         │
  │      (keeps normal-lane latency bounded behind at most 1 window)    │
  └───────────────────────────────┬─────────────────────────────────────┘
                                  │ (alternates with Low-Priority)
  ┌───────────────────────────────▼─────────────────────────────────────┐
  │ 3. FILE TRANSFERS  (Download / Upload chunks)                       │
  └─────────────────────────────────────────────────────────────────────┘
```

- **Chunking (`chunk_transfer`):** Transfers `> 512 KiB` are split on element/pixel boundaries into `Start` → `Batch`* → `End`. The client buffers chunks and publishes atomically on `End`. Only `End` may merge with following small messages.
- **Heartbeat:** Server pings every `timeout / 4` (default 5 s / 20 s timeout) and sends `KeepAlive` if idle, releasing blocking waits (`wait=true`, blocking takes, `Query::ask`) if a client disappears.

#### Concurrent `Value` Writes ("Server Wins")

Implemented in [`value.rs`](../crates/egui-states/src/server_core/states/value.rs):

```mermaid
sequenceDiagram
    participant Srv as Server ValueCore (pending, synced)
    participant Cli as Active Client

    Note over Srv: On connect: sync() sets synced=true, pending += 1
    Srv->>Cli: Sync(value=A)
    Cli-->>Srv: Ack(id)  [pending: 1 → 0]

    Note over Srv,Cli: Concurrent edit race:
    Srv->>Srv: server.set(B) → store B, pending: 0 → 1, mirror.full()
    Cli->>Cli: user edits → C (optimistic local update)
    Srv->>Cli: Value(B)
    Cli->>Srv: Value(C) [arrives while pending == 1!]
    Note over Srv: pending > 0 ⇒ DROPPED!<br/>(not stored, no callback, no mirror.full())
    Cli->>Cli: receives Value(B) → overwrites local C with B
    Cli-->>Srv: Ack(id)  [pending: 1 → 0]
    Note over Srv,Cli: Both converge to B (server wins)

    Cli->>Srv: Value(D) [arrives while pending == 0]
    Note over Srv: Stored D, triggers callback, calls mirror.full()<br/>so passive clients also receive D!
```

#### Bulk Backpressure, Acknowledgements & Split Image Updates

- **1-in-flight transfer per state (or per key for `*Multi`):** Each state/key holds a transfer scheduler that waits for the previous `Ack` / `AckKey` before enqueueing the next transfer. `wait = true` additionally waits for the new transfer's `Ack`; `is_idle()` checks non-blockingly so live producers can skip frames. Keys of `DataMulti`, `ImageMulti`, and `DataMultiTake` acknowledge independently.
- **Split image updates (`max_lines`):** Sends horizontal strip transfers one per `Ack` for progressive UI repainting. A subsequent full `set` or covering forced update drops unsent waiting strips while waiting for the in-flight strip. For passive clients, all strips are packed into a single shared `Update` (`share_parts`).
- **Takes (`ValueTake`, `DataTake`, `DataMultiTake`):** Non-blocking `Data*Take` acks on arrival; `blocking = true` acks only when the UI calls `.take()`; `cache = true` retains the last value for reconnecting/newly joining clients.

---

### 3.4 Passive-Client Synchronization (O(1) Pull Architecture)

#### Shared `StateSlot` vs. Private `Cursor`

```text
  Hub (shared across server)                 Each Passive Task (on StatesPassive RT)
  ┌────────────────────────────────────┐     ┌────────────────────────────────────────┐
  │ states: OnceLock<Box<[Installed]>> │     │ cursors: Vec<Cursor>     (NO MUTEX!)   │
  │  [0] Value       -> StateSlot      │◄────┤  [0] Cursor::Whole(seq)                │
  │  [1] Static      -> StateSlot      │◄────┤  [1] Cursor::Whole(seq)                │
  │  [2] VecState    -> StateSlot      │◄────┤  [2] Cursor::Whole(seq)                │
  │  [3] Data        -> StateSlot      │◄────┤  [3] Cursor::Whole(seq)                │
  │  [4] ImageMulti  -> StateSlot      │◄────┤  [4] Cursor::Keyed { seq, pending, .. }│
  │  [5] DataTake    -> StateSlot      │◄────┤  [5] Cursor::Takes { seq, cached, .. } │
  │                                    │     │                                        │
  │ waiters: AtomicUsize               │     │ retry_at: Vec<Option<Instant>>         │
  │ wake: Notify                       │     │   (per-state 5 ms contention backoff)  │
  └────────────────────────────────────┘     └────────────────────────────────────────┘
```

#### The Four `StateSlot` Strategies

Defined in [`slot.rs`](../crates/egui-states/src/server_core/passive/slot.rs) and consumed in [`take.rs`](../crates/egui-states/src/server_core/passive/take.rs):

| Slot Kind | States | Producer Path (under storage lock) | Viewer Path (`take_*`) | Bounds / Fallback |
|---|---|---|---|---|
| **`Snapshot`** | `Value`, `ValueStatic` | **Lock-free:** `seq += 1` only | Reuse `cache` if `cached_seq >= head`; else `try_read()`, clone value, release lock, encode, cache `Update` | 1 cached `Update` max; cleared when last viewer leaves |
| **`Whole`** | `Data`, `Image`, `VecState`, `MapState` | **Set:** replace shared `base`.<br>**Update:** append to `updates` sliding window.<br>**Collection item:** if `unread > 4`, set `item_burst=true` and do **lock-free** `seq += 1` | **Fast path (`try_read`):**<br>• `cursor < base_seq` (contiguous) → `[base, ...updates]`<br>• `cursor >= updates_prev_seq` → `[u for u in updates if u.seq > cursor]`<br>**Fallback:** `try_read()` storage → encode → `cache_snapshot()` for sibling viewers | `≤ 32` updates (`≤ 4` unread items for collections), `updates_bytes < limit`, `base_bytes ≤ 2*limit`, `base+updates ≤ limit + 64 KiB` (`limit = max(state_size, 64 KiB)`) |
| **`Keyed`** | `DataMulti`, `ImageMulti` | Per-key `WholeJournal` + `(seq, key)` log. `reset` bumps `reset_seq` and collapses table | If `kc.seq == 0 \|\| kc.seq < reset_seq \|\| kc.seq < min_log_seq` → send `Reset` + queue present keys (`1 key/turn`). Otherwise scan `log` for `s > kc.seq`, skipping keys already sent via `sent_at`. Each key uses per-key `WholeJournal` or cached snapshot | Collapses when `keys > 2*present + 16`, `queued_bytes >= limit`, or `based_bytes > 2*limit`; shrinks tables `> 64` on collapse & drain |
| **`Takes`** | `ValueTake`, `DataTake`, `DataMultiTake` | Append `Take` or `Control(Remove/Reset)` to bounded `TakeJournal`. Encoding gap or `> 4096` controls bumps `round_seq` | If `tc.seq == 0 \|\| tc.seq < round_seq` → cache round (`Reset` + cached keys 1/turn, skipping keys superseded by newer queue entries). Then drain leading controls + 1 take per turn (or all takes for `ValueTake`) | Keeps newest `16` takes & `≤ 64 MiB` (always keeps newest take); `≤ 4096` controls before new cache round |

#### Shared Encoding & Shared Snapshot Caching

```mermaid
sequenceDiagram
    participant Prod as Producer
    participant Slot as StateSlot (Whole / Snapshot)
    participant V1 as Viewer 1
    participant V2 as Viewer 2..20

    Note over Prod,V2: Case A: Bulk set / update (encode once)
    Prod->>Prod: wants_encoding() == true → encode into Update (Arc<[(Bytes, bool)]>)
    Prod->>Prod: Lock storage, store data
    Prod->>Slot: mark_base(&update) / mark_update(&update)  [O(1), clones Arc]
    Prod->>Prod: Push SenderData::Shared(Bytes) to Active queue
    V1->>Slot: try_read(cursor) → gets cloned Arc (zero storage lock, zero encode!)
    V2->>Slot: try_read(cursor) → gets same Arc (zero storage lock, zero encode!)

    Note over Prod,V2: Case B: Join or overflow (snapshot once, share with all)
    V1->>Slot: try_read(cursor) → None (cache miss)
    V1->>Prod: storage.try_read() (non-blocking) → capture/clone → drop lock
    V1->>V1: Encode snapshot → Update
    V1->>Slot: cache_snapshot(snap_seq, &snap)
    V2->>Slot: try_read(cursor) → CACHE HIT! Reuses exact same Bytes pointer
```

#### Passive Task Loop: Turn Order, Adaptive Pacing & Contention

Implemented in [`serve.rs`](../crates/egui-states/src/server_core/passive/serve.rs):

```mermaid
stateDiagram-v2
    [*] --> Idle: First frame sent & cursors caught up

    Idle --> BuildTurn: Hub::wake notifies (0 ms latency)\nor retry_at deadline fires
    BuildTurn --> SendFrames: Turn built:\n1. All eligible Small states\n2. One Bulk/LowBulk unit (round-robin)\n3. Pending repaint
    BuildTurn --> Idle: Nothing eligible (register on Hub::wake before re-check)

    SendFrames --> BuildTurn: more_units == true\n(0 ms: drain keyed/takes chunks immediately)
    SendFrames --> Pacing: more_units == false\n(completed turn: sleep PACE = 4 ms / 250 Hz)

    Pacing --> BuildTurn: 4 ms elapsed (bursts coalesced into 1 turn)

    note right of BuildTurn
      If storage.try_read() returns None:
      • sets out.blocked = true immediately (no sleep!)
      • sets retry_at[state] = now + 5 ms
      • other states & heartbeats continue unblocked
    end note
```

#### Strict Lock Ordering

```text
  State Storage Lock (RwLock / Mutex)  ──►  StateSlot Journal / Cache Mutex
```

- Producers lock storage first, store the change, then mark `StateSlot` under the same lock.
- Passive tasks never hold a `StateSlot` mutex while attempting a storage lock (asserted in debug builds by `assert_no_slot_lock()` in [`slot.rs`](../crates/egui-states/src/server_core/passive/slot.rs)), never hold locks across `.await`, and never touch active-client scheduler locks.
- `Hub::conns` is only locked on join, leave, `clients()`, `close_*`, and `repaint()`, never on state mutations. `on_disconnect` is queued inside `Hub::leave_then` under `Hub::conns.write()` so a replacement viewer is always announced after the departing viewer's `on_disconnect`.

---

### 3.5 Summary Matrix by State Type

| State | Direction | Active Sync & Pacing | Passive Sync (`StateSlot` Kind) | Converges on Burst? |
|---|---|---|---|---|
| `Value` / `ValueAtomic` | Bidirectional (server wins) | Normal lane, `pending` acks | `Snapshot` (server sets + stored active edits) | Yes (latest) |
| `Static` | Server → Client | Normal lane, unacked | `Snapshot` | Yes (latest) |
| `VecState` / `MapState` | Server → Client | Normal lane, item deltas or chunked `All` | `Whole` (item deltas up to 4 unread, then lock-free burst → cached snapshot) | Yes (latest) |
| `Data` / `Image` | Server → Client | Normal or Low-Priority lane, 1-in-flight `Ack`, 512 KiB chunks | `Whole` (shared `base` + up to 32 updates → cached snapshot) | Yes (latest) |
| `DataMulti` / `ImageMulti` | Server → Client | Per-key `AckKey`, 512 KiB chunks | `Keyed` (per-key journal + log, 1 key/turn; collapses on churn/bytes) | Yes (all keys) |
| `ValueTake` | Server → Client (event) | Normal lane; ack on `.take()` if `blocking` | `Takes` (unacked; queue of 16 / 64 MiB; all pending sent per turn) | Keeps newest takes |
| `DataTake` / `DataMultiTake` | Server → Client (event) | `Ack`/`AckKey` on arrival (or `.take()` if `blocking`); optional `cache` | `Takes` (cache rounds + queued takes/controls; drops oldest on overflow) | Cache + newest takes |
| `Signal`, `Request`, `Query`, `Download`, `Upload` | Active-only | Normal lane (or transfer lane); `Signal`/`Request` use callback workers (`single` or `queue` mode) | Not mirrored (passive writes dropped & warned once per kind; passive error reports still forwarded with per-client & server-wide budgets) | N/A |

---

## 4. Historical Context (Prior Review Rounds)

Earlier commits on `feat/multi-client` (`179411b..20270a2`) underwent three review rounds prior to this refactor:

| Round | Reviewed head | Fix commits |
|---|---|---|
| 1 | `179411b` | `179411b..0ac9d66` |
| 2 | `0ac9d66` | `0ac9d66..c89d0fb` |
| 3 | `c89d0fb` | `c89d0fb..daf756a` |
