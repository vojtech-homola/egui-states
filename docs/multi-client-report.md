# Multi-client: state after the last review round

Written 2026-12-02. It records where the multi-client work stands after the
third and last review round: what that round found, what was verified, what
was left alone, and which decisions are still open.

- Pull request: [#95](https://github.com/vojtech-homola/egui-states/pull/95),
  a draft against `main`.
- Code head: `daf756a` on `feat/multi-client`. All 19 CI checks pass on it,
  on Linux, Windows and macOS.
- Design: [multi-client.md](multi-client.md). Plan:
  [multi-client-plan.md](multi-client-plan.md).

Like the design and the plan, this file is meant to be deleted once the
feature has landed.

## How the work was reviewed

The implementation was reviewed against `main` in three rounds. Each round
used five independent reviewers (GPT 6.2 Sol, GPT 6.2 Astra, Gemini 4 Neon,
hy4, DeepSeek V4.1 Flash) plus a review by the orchestrating agent, and its
findings were fixed by a separate agent.

| Round | Reviewed head | Fix commits |
|---|---|---|
| 1 | `179411b` | `179411b..0ac9d66` |
| 2 | `0ac9d66` | `0ac9d66..c89d0fb` |
| 3 | `c89d0fb` | `c89d0fb..daf756a` |

## What the last round found

No reviewer found a defect in the passive synchronization or the locking.
The findings were in the fixes of the round before, and all are fixed:

- **`Request::send`** could deadlock if the role changed from passive to
  active during the call; the encoding no longer runs under the request's
  lock (`638da3d`).
- **Viewer error reports** were bounded per connection only, so reconnecting
  bypassed the bound. There is now also a bound for all viewers of a server:
  64 reports and 1 MiB (`831d671`).
- **`connect_as`** could start an attempt with the old role when it raced a
  `disconnect()`; the decision is now made under the same lock (`9395681`).
- **Python callback setters** could leave a callback unregistered when two
  threads replaced it at once; they are now serialized by one lock
  (`3f80dd0`).
- **Smaller ones:** a viewer's reader now yields inside a large frame
  (`7015901`), and four statements in the documents are corrected
  (`4cb81c3`).

## CI

The first run failed on Windows and macOS with one test each, both new in
this branch and both depending on platform timing; the code was right. Both
tests are fixed (`1f8d3ce`, `56452ab`).

A third failure on macOS was `a_panicking_destination_picker_fails_the_offer`,
a test that was already flaky on `main`. It was a one-line race in the test,
so it was fixed too (`daf756a`).

## What is not verified

- The last nine commits (`c89d0fb..daf756a`) were read by the orchestrating
  agent and pass CI, but had no independent review.
- The browser client only compiles; it was not run.
- All bench numbers are the implementing agents' measurements; they were not
  re-run independently.

## Left alone on purpose

- One contended bulk state delays a viewer's other states by 5 ms per turn.
  It needs a read callback that holds a state's lock for long.
- A keyed entry can keep its peak allocation while a few keys stay pending.
- A collection's item message is built even when no client would take it;
  the fix would touch the single-client hot path.

Known on `main` and not changed by this work:

- `server.stop()` can wait for an active client that stopped reading.
- A TLS download test can hit a port collision.

## Performance

Measured on loopback with the benches in `crates/egui-states-bench`.

- **Single-client mode:** every bench case steady enough to decide is within
  2 % of the commit before each step. Several loopback cases are too noisy to
  decide either way.
- **One viewer that keeps up:** a `Value` burst is about 4 % slower for the
  active client; `Static` and `VecState` bursts are within about 5 to 10 %.
- **Three viewers that keep up:** `Static` and `VecState` bursts are about
  7 % slower; `Data` adds and image updates 6 to 14 %; a `Value` burst is
  about 25 % slower.
- **A slow or stalled viewer** does not slow the active client.

## Open decisions

1. **Whether the 2 ms linger commit `0ac9d66` stays.** A viewer's thread
   waits 2 ms after a turn with work before it sleeps again. It brought three
   viewers from about 3.5 to 4.6 times the single-client burst time to about
   1.07 times. The first version was meant to have no rate cap, so it is a
   single commit that can be dropped on its own. Recommendation: keep it.
2. **Whether a `Value` burst about 25 % slower for the active client with
   three viewers is acceptable.** The provisional target was 10 %.
3. **When to delete `multi-client.md`, `multi-client-plan.md` and this
   file.** The plan says once the feature has landed.

The pull request is still a draft and was two dependency-update commits
behind `main` when this was written; it merged cleanly.
