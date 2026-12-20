# Resolver service Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every `/play` lookup goes through one bot-wide resolver that knows what is waiting, running and done, shares one limit fairly between servers and people, and can cancel a server's lookups.

**Architecture:** A `Resolver` in `crack-music` owns a job table, hands out run slots, and holds the bot's one `Arc<dyn Backend>` (`crate::music::lookup`, shipped in v0.55.2). A client hands it a `Job` and a `Lookup`; `Resolver::run` waits for the job's turn, calls `Backend::resolve`, and records the result. The lookup still runs inside the caller's future, so dropping that future ends it. The queue gains one rule (a block plays in block order) so list places may fill in any order.

**Tech Stack:** Rust, tokio (`Notify`/`oneshot`, `time`), futures `FuturesUnordered`.

**Spec:** `docs/superpowers/specs/2026-12-19-resolver-service-design.md` (owner decided approach A, a bot-wide limit, and order-in-the-queue on 2026-12-19).

## Rulings made while planning (to tell the owner)

1. **The resolver sits on the backend trait.** (Replaces the earlier ruling "no backend trait yet": the owner asked for the seam first, and it shipped as v0.55.2, #713.) The resolver owns the `Arc<dyn Backend>` and is the only caller of `Backend::resolve` for `/play`. Its tests use `ScriptedBackend`. The time limit moves from the list loader into the resolver and is reported as `LookupError::TimedOut`. Cost if wrong: none known; a second backend later is a change inside the resolver.
2. **Only `/play` at the end of the queue goes through the resolver** (single tracks, and lists added to the end). A list added with `mode:next`, and the fetch of a playlist's track listing, keep the old path, as they do in v0.55.2: `mode:next` needs places reserved at the front of the queue, which `reserve_many` does not do. Autoplay, the guessing-game clip and the dashboard add also keep their direct calls. Cost: those lookups are outside the limit and the records until a follow-up; a `mode:next` list still loads the old way.
3. **Priority is static.** Within one person's jobs a single-track request goes before list jobs, then first come first served. "Nearest to playing first", fed by the queue's live order, is left for later. Cost: after a shuffle of a loading list, lookups follow the old order.
4. **Status is a typed snapshot and metrics.** No command or dashboard panel shows it yet.
5. **Cancel is per server.** `/stop` and `/leave` cancel that server's jobs. Cancel per block arrives with the block-removal command.

## Global Constraints

- Typed serde only; no `serde_json::json!`/`Value` for owned data.
- No std mutex guard, queue state lock or queue lease held across an `.await`.
- No pending entry is ever played, prepared or recorded.
- `resolve_concurrency` keeps its name, env `RESOLVE_CONCURRENCY`, default 4, clamp 1..=16. Its meaning becomes bot-wide.
- Per-lookup time limit stays 60 s; a timeout counts as not found.
- Reply strings are unchanged from v0.55.0.
- Records kept: the last 500 finished jobs, in memory only.
- Build env: `CARGO_TARGET_DIR=/home/lothrop/.cache/cargo-target-bfd AWS_LC_SYS_USE_SYSTEM=0`. Before each commit: `cargo +nightly fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `python3 scripts/check_changelog.py`, `python3 scripts/check_waivers.py`.
- Commit trailer, exactly these two last lines and no other `Co-Authored-By`:
  `Claude-Session: https://claude.ai/code/session_017zqkE9nEBf8vxh1Vm3zf6s`
  `Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)`
- Do not push, tag or open a PR.

## Review Focus

- A slot leaked by a job whose future is dropped mid-lookup: the limit must not shrink over time.
- A list whose first lookup is slow: later places fill, nothing plays out of order, and playback starts the moment the first place fills.
- One server loading 300 tracks while another server does one `/play`: the single play gets the next free slot.
- `/stop` during a load: waiting jobs end at once, running ones are dropped, the command returns, the slots are free.
- A lookup that panics or returns an error: its slot is released and its record says so.

---

### Task 1: A block plays in block order

**Files:**
- Modify: `crack-music/src/music/guild_queue.rs` (`State::next_up`, `State::settle_front`; tests)

**Interfaces:**
- Produces: the rule "a ready entry is not next while an entry of the same block that precedes it in storage order is still pending". Entries of other blocks are unaffected. `advance` and `reconcile` inherit it through `next_up`.

- [ ] **Step 1: Failing tests** in `guild_queue.rs` `tests`:
  - `a_later_place_of_a_list_does_not_play_before_an_earlier_loading_one`: `reserve_many` a, b, c; fill c → no play; fill a → a plays; skip → nothing plays (b pending, c behind it); fill b → b plays; skip → c plays.
  - `a_list_with_a_given_up_place_plays_on`: reserve a, b, c; fill b and c; drop a's reservation → b plays.
  - `another_blocks_ready_track_still_plays_past_a_loading_list` (linear and round-robin): list of two pending places, then `push` a ready track by another user → it plays.
  - `filling_out_of_order_keeps_list_order`: fill c, b, a in that order, playing through with skips → play order a, b, c.
  - The existing `a_list_keeps_its_block_when_one_place_is_dropped_and_another_filled` asserts `[c ready, a pending]`; under the new rule the order stays `[a pending, c ready]` and nothing plays. Update it and say so in the report.
- [ ] **Step 2: Run** `cargo test -p crack-music guild_queue`; the new tests fail.
- [ ] **Step 3: Implement** in `next_up` (and `settle_front` if it does not go through `next_up`).
- [ ] **Step 4: Run** the full checks; all pass. End-of-queue tests (`dry`, `RanDry`, `owe_end`) must stay green untouched.
- [ ] **Step 5: Commit** `feat(queue): a block plays in block order`.

### Task 2: The resolver

**Files:**
- Create: `crack-music/src/music/resolver.rs`
- Modify: `crack-music/src/music/mod.rs` (`pub mod resolver;`; `MusicData` gains `resolver: Arc<Resolver>` and loses its `backend` field, which the resolver now holds)
- Modify: the metrics crate (`crack-metrics`) for two gauges and two histograms

**Interfaces:**
- Produces (all `pub`, in `crate::music::resolver`):
  - `pub struct JobId(Uuid)`.
  - `pub enum Kind { Single, List }`.
  - `pub struct Job { pub guild: GuildId, pub owner: Requester, pub kind: Kind, pub block: Option<Uuid>, pub place: Option<Uuid>, pub label: String }`.
  - `pub enum Outcome { Found, NotFound, TimedOut, Cancelled, Dropped }` (`Dropped`: the caller's future went away).
  - `pub struct Record { pub id: JobId, pub job: Job, pub submitted: Instant, pub started: Option<Instant>, pub finished: Instant, pub outcome: Outcome }` (tokio `Instant`).
  - `pub struct ResolverView { pub limit: usize, pub running: Vec<JobView>, pub waiting: Vec<JobView>, pub recent: Vec<Record> }`, `pub struct JobView { pub id: JobId, pub job: Job, pub waited: Duration, pub ran: Option<Duration> }`.
  - `pub enum RunError { Cancelled, Lookup(LookupError) }` (`LookupError` from `crate::music::lookup`; a timeout is `Lookup(LookupError::TimedOut)`).
  - `Resolver::new(limit: usize, backend: Arc<dyn Backend>) -> Arc<Self>`.
  - `async fn run(&self, job: Job, lookup: Lookup) -> Result<Found, RunError>` — registers the job as waiting; when granted a slot calls `backend.resolve(lookup)` under a 60 s timeout; records `Found` for `Ok`, `TimedOut` for a timeout or `LookupError::TimedOut`, `NotFound` for any other `LookupError`, or `Cancelled`; frees the slot. Dropping the returned future at any point removes or finishes the job as `Dropped` and frees its slot (a drop guard). Tests drive it with `ScriptedBackend` (answers, delays, hangs).
  - `fn cancel_guild(&self, guild: GuildId) -> usize` — waiting jobs of that guild end `Cancelled` at once; running ones are told to stop and their `run` returns `Err(RunError::Cancelled)`.
  - `fn snapshot(&self) -> ResolverView`.
- Scheduling (a pure, synchronous `Schedule` type inside the module, tested without tokio): the next job to start is chosen by rotating over guilds that have waiting jobs, and inside the chosen guild over its owners; inside an owner, `Kind::Single` before `Kind::List`, then submission order. A guild or owner that just started a job goes to the back of its rotation.
- Metrics: gauges `resolver_waiting`, `resolver_running`; histograms `resolver_wait_seconds`, `resolver_run_seconds`, named in the crate's existing style.

- [ ] **Step 1: Failing tests** in `resolver.rs`:
  - `Schedule`: two guilds alternate; two owners in a guild alternate; an owner's single goes before their list jobs; submission order within a kind; removing a waiting job.
  - `never_more_than_the_limit_runs` (limit 2, five jobs).
  - `a_single_play_elsewhere_gets_the_next_free_slot` (guild A has ten list jobs waiting, guild B submits one).
  - `a_dropped_run_frees_its_slot` (drop while waiting; drop while running; then `limit` more jobs all start).
  - `a_lookup_over_a_minute_is_timed_out_and_frees_its_slot` (paused clock).
  - `cancel_guild_ends_waiting_and_running_jobs_and_leaves_other_guilds`.
  - `a_panicking_lookup_frees_its_slot` (`catch_unwind` around the awaited `run` via `tokio::spawn` + join error).
  - `records_are_capped_at_500_and_carry_timings`; `snapshot_lists_running_and_waiting_with_ages`.
- [ ] **Step 2: Run** them; they fail.
- [ ] **Step 3: Implement.** State behind one std `Mutex`, never held across an await. Each waiting job holds a `oneshot::Receiver<()>` (or `Notify`) fired when it is granted; a per-job cancel signal `run` selects on.
- [ ] **Step 4: Run** the full checks; all pass.
- [ ] **Step 5: Commit** `feat(resolver): a bot-wide lookup scheduler with records`.

### Task 3: `/play` uses the resolver

**Files:**
- Modify: `crack-core/src/music/queue_logged.rs` (`reserve_and_resolve` / `queue_into`'s lookup, `load_list`, `ListJob`)
- Modify: where `/stop` and `/leave` are carried out (`crack-music/src/music/ops/`), to call `cancel_guild`
- Modify: `crack-core/src/lib.rs` (`DataInner` builds one `Resolver` over the one `LocalBackend` with `get_resolve_concurrency()`; `with_ct_client` rebuilds both; `music_data()` clones the `Arc`)
- Modify: `CHANGELOG.md`, `Cargo.toml` (`0.56.0`), `Cargo.lock`

**Interfaces:**
- Consumes: Task 1's rule; Task 2's `Resolver::run`, `cancel_guild`, `Job`, `Kind`, `RunError`; v0.55.2's `Lookup`, `For`, `Found`, `Via`, `LookupError`.
- Produces: no new public API. `ListJob.concurrency` is removed; `load_list` and `lookup_and_settle` take `&Resolver` where they took `&dyn Backend`.

- [ ] **Step 1: Failing tests**
  - Single track: `a_single_play_runs_as_a_resolver_job` (the record exists with `Kind::Single`, the reserved place's id, `Found`); a failed lookup records `NotFound` and the place is given up as today.
  - List loader (extend the scripted-resolver tests):
    - `places_fill_as_lookups_land_and_the_list_still_plays_in_order` (lookup 2 returns before lookup 1: place 2 is filled first, the only play request is place 1's after it fills).
    - `a_slow_first_lookup_does_not_hold_the_rest` (place 1 never returns within the test; places 2..N are filled).
    - `a_list_uses_the_bot_wide_limit` (resolver limit 2: never more than 2 lookups in flight across two lists loading at once).
    - `stop_ends_a_load_at_once` (`cancel_guild` then the loader returns without waiting for in-flight lookups; nothing pending remains).
    - The v0.55.0 tests keep passing with their meaning: missing tracks named, a removed place is not missing, nothing found is an error, the timeout.
  - `/stop` and `/leave` call `cancel_guild` (test at the ops level with a fake).
- [ ] **Step 2: Run** them; they fail.
- [ ] **Step 3: Implement.** Single track: `lookup_and_settle` calls `resolver.run(Job { kind: Single, .. }, Lookup { query, at })` where it called `backend.resolve`; `RunError::Lookup(e)` takes the existing lookup error path and `Cancelled` gives the place up. Lists: replace the `buffered` stream with one future per place in a `FuturesUnordered`, each `resolver.run(Job { kind: List, block, place, .. }, Lookup { query, at: For::Back })` guarded by the existing `live` check before it asks for a slot; settle each result as it completes, in any order. The caller still builds the queue track, writes the play history and sends the rescue notice once per `/play` on the first `Via::Node`, as in v0.55.2. Keep the 1 s tick, the redraw cadence, the outcome and its strings. Remove `LIST_LOOKUP_TIMEOUT` from the loader (the resolver owns the limit).
- [ ] **Step 4: Changelog** `## v0.56.0 (2026-12-19)`: `### Changed` — lookups share one bot-wide limit (`resolve_concurrency`, default 4, was per list) with fair turns between servers and people; a list's tracks fill in as each is found and a slow one no longer holds the rest; `/stop` and `/leave` end a load at once. Bump the workspace version.
- [ ] **Step 5: Run** the full checks; all pass.
- [ ] **Step 6: Commit** `feat(play): lookups go through the bot-wide resolver (v0.56.0)`.
