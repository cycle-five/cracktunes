# Own Queue, Step 1 (reads and events through our types) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every read of the music queue and every track event outside crack-music's queue modules goes through plain crack-music types, while songbird still owns the queue; ship as v0.50.0 with no behaviour change.

**Architecture:** Additive first, then migrate, then remove. Tasks 2–3 add plain read types, a queue listener and an opaque playing-track handle to crack-music, built on songbird internally. Tasks 4–8 move every consumer in crack-core onto them. Task 9 removes the old songbird-typed surface, turns on a `disallowed-types` lint, and bumps the version. The workspace compiles and all tests pass after every task.

**Tech Stack:** Rust workspace (crack-music, crack-core, crack-testing, crack-common), songbird fork, serenity/poise, tokio, clippy `disallowed-types`.

**Spec:** `docs/superpowers/specs/2026-12-08-own-queue-design.md` (this plan is its "Step 1"). One deliberate deviation: `ops::Done`/`Settle` and the read functions keep taking `&Arc<Mutex<Call>>` in this step. `Call` is a connection type the lint does not ban, and the per-guild queue registry that replaces it only exists from step 2.

## Global Constraints

- **No behaviour change.** Existing tests keep their assertions; only setup and types change. A test whose assertion has to change is a finding: stop and report it.
- The lint's banned types (final, Task 9): `songbird::tracks::{Track, TrackHandle, TrackQueue, TrackState, PlayMode, LoopState}` and `songbird::events::TrackEvent` (also reachable as `songbird::TrackEvent`). `EventHandler`, `EventContext`, `Call`, `Songbird`, `AuxMetadata`, `Input`, `YoutubeDl`, `PlayError`, `ControlError` are NOT banned.
- After Task 9 the only modules allowed to name banned types are `crack-music/src/music/{queue.rs, track_data.rs, playing.rs}` and `crack-music/src/music/ops/`. Test code is held to the same rule.
- Entry ids in this step are songbird's own track uuids (`TrackHandle::uuid()`).
- Rust rules for this repo: explicit imports, no glob imports in non-test code; typed serde only (no `serde_json::json!`/`Value`); `#[expect(..., reason = "...")]` rather than `#[allow]` for new suppressions; never `cargo update -p songbird`; build and test with `--locked`.
- No test may touch the live network.
- Never run `cargo clean`. The shared target dir is `~/.cache/cargo-target`.
- Run every local build/test/clippy under the memory cap. Put the cargo command in a script file and run it as:
  `systemd-run --user --scope --quiet -p MemoryMax=12G -p MemorySwapMax=0 -p OOMPolicy=continue -- bash <script>`
  (systemd-run expands `$VAR` in its own arguments, so never inline shell variables after `--`).
- Test commands: `cargo nextest run --locked -p <crate>`; lint: `cargo clippy --locked --workspace --all-targets -- -D warnings`. Database tests need the local Postgres container named `pg` (check with `docker --context default ps`); if it is not running, report that instead of starting or faking one.
- Commits: stage named files only (never `git add -A`). Every commit message ends with exactly this trailer and no other `Co-Authored-By` line:
  `Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)`
- Do not push, tag, or open a pull request. The controller does that.

## Review Focus

1. **A driver that never answers.** `get_info()` on an offline or stalled call hangs. Every position/flag read stays bounded by `ops::TRACK_INFO_TIMEOUT` and reads as "unknown", as today (Task 2 test `playback_of_a_stalled_driver_is_none`).
2. **A track built without metadata.** `/queue` shows a blank row, not an error or panic (Task 2 test `an_entry_without_metadata_has_none`).
3. **A panicking listener.** One panic must cost one event, not the guild's queue (Task 3 test `a_panicking_queue_listener_does_not_stop_the_next_event`).
4. **A walk-on theme ending.** It must still be filtered out before autopause/autoplay/status run (Task 6 keeps the `without_themes` tests passing against entry ids).
5. **A track that ended before a watcher could be armed.** `/gp` aborts and a theme refunds, as today (Task 3 test `watching_an_ended_track_is_track_gone`).

---

### Task 1: Delete the dead queue in crack-testing

**Files:**
- Delete: `crack-testing/src/queue.rs`
- Modify: `crack-testing/src/lib.rs` (the `mod queue`/`pub use queue::CrackTrackQueue` lines, the `q` field of `CrackTrackClient` at ~102 and its initialisers, `ensure_queue` at ~483, and every method whose only purpose is to feed it: the ones calling `ensure_queue` at ~501, ~511, ~522, ~531, ~536, ~541)

**Interfaces:**
- Produces: nothing. `crack_testing::CrackTrackQueue` no longer exists.

- [ ] **Step 1:** Confirm nothing outside crack-testing uses it: `rg -n 'CrackTrackQueue|ensure_queue|enqueue_query|build_display|get_display' --glob '*.rs' .` and list each hit outside `crack-testing/src/`. If a method on `CrackTrackClient` that calls `ensure_queue` has a caller outside crack-testing, keep that method's resolving behaviour and drop only the queue push; report it.
- [ ] **Step 2:** Delete the file, the field, `ensure_queue`, and the queue-only methods. Keep `resolve_track` and everything that resolves.
- [ ] **Step 3:** Run `cargo nextest run --locked -p crack-testing` and `cargo check --locked --workspace --all-targets`. Expected: pass, no unused-import warnings.
- [ ] **Step 4:** Commit: `refactor(testing): delete the unused CrackTrackQueue`.

---

### Task 2: Plain read types and readers in crack-music

**Files:**
- Create: `crack-music/src/music/view.rs` (plain types; names no songbird track type)
- Create: `crack-music/src/music/playing.rs` (the songbird-touching readers)
- Modify: `crack-music/src/music/mod.rs` (declare both modules)
- Modify: `crack-music/src/music/remote.rs` (build `TrackSummary`/`QueueState` from the new readers; `Requester` moves to `view.rs` and is re-exported from `remote` so crack-web is untouched)
- Modify: `crack-music/src/music/audit.rs` (add `track_ref_of`)

**Interfaces:**
- Produces, in `crack_music::music::view`:

```rust
pub enum Requester { Auto, User(UserId) }            // moved from remote.rs, same derives

#[derive(Debug, Clone)]
pub struct QueueEntry {
    pub id: uuid::Uuid,
    pub meta: Option<songbird::input::AuxMetadata>,   // None: the track carries none
    pub requester: Option<Requester>,                 // None: could not be read
}
impl QueueEntry {
    pub fn title(&self) -> Option<&str>;
    pub fn url(&self) -> Option<&str>;                // meta.source_url
    pub fn duration(&self) -> Option<Duration>;
    pub fn requester_id(&self) -> Option<UserId>;     // Auto => UserId::new(1), as stored today
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Playback {
    pub position: Duration,
    pub play_time: Duration,
    pub playing: bool,   // PlayMode::Play
    pub paused: bool,    // PlayMode::Pause
    pub looping: bool,   // LoopState::Infinite
}

#[derive(Debug, Clone, Default)]
pub struct QueueView {
    pub channel: Option<serenity::all::ChannelId>,
    pub entries: Vec<QueueEntry>,                     // entries[0] is the current track
}
impl QueueView {
    pub fn current(&self) -> Option<&QueueEntry>;
    pub fn upcoming(&self) -> &[QueueEntry];
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn ids(&self) -> std::collections::HashSet<uuid::Uuid>;
}
```

- Produces, in `crack_music::music::playing`:

```rust
pub async fn queue_view(call: &Arc<Mutex<Call>>) -> QueueView;       // no driver round trip
pub async fn current_entry(call: &Arc<Mutex<Call>>) -> Option<QueueEntry>;
pub async fn queue_len(call: &Arc<Mutex<Call>>) -> usize;
/// None: nothing is current, or the driver did not answer within ops::TRACK_INFO_TIMEOUT.
pub async fn playback(call: &Arc<Mutex<Call>>) -> Option<Playback>;
pub(crate) async fn entry_of(handle: &TrackHandle) -> QueueEntry;    // never panics, never errors
pub(crate) fn playback_of(state: &TrackState) -> Playback;
```

- Produces, in `crack_music::music::audit`: `pub fn track_ref_of(entry: &QueueEntry) -> TrackRef` giving exactly what `track_ref(&TrackHandle)` gives for the same track.

- [ ] **Step 1: Write failing tests** in `playing.rs` (`#[cfg(test)] mod test`), using `ops::test_support::standalone_call` and `queue::{new_track, enqueue}` to build tracks from `songbird::input::File::new("/nonexistent/x.mp3")`, as the existing `queue.rs` tests do:

```rust
#[tokio::test] async fn a_view_lists_tracks_in_play_order_with_who_asked()
//  enqueue A (requester 42, title "a"), B (no requester → Auto, title "b")
//  assert view.entries.len() == 2; entries[0].title() == Some("a");
//  entries[0].requester == Some(Requester::User(UserId::new(42)));
//  entries[1].requester == Some(Requester::Auto); view.current().unwrap().id == handle_a.uuid()
#[tokio::test] async fn an_entry_without_metadata_has_none()
//  new_track(source, None, None) → entries[0].meta.is_none(), title() == None
#[tokio::test] async fn an_empty_call_views_empty()
//  view.is_empty(); current_entry == None; queue_len == 0; playback == None
#[tokio::test] async fn playback_of_a_stalled_driver_is_none()
//  a standalone (offline) call with one track: playback(&call).await within 2 × TRACK_INFO_TIMEOUT
//  is None or a default-valued Some; it must return (wrap in tokio::time::timeout and assert Ok).
#[test] fn playback_reads_pause_and_infinite_loop()
//  playback_of(&TrackState{ playing: Pause, loops: Infinite, position: 61s, .. })
//  == Playback{ paused: true, looping: true, playing: false, position: 61s, .. }
#[tokio::test] async fn track_ref_of_matches_track_ref()   // in audit.rs
//  for one enqueued track: track_ref_of(&entry_of(&h).await) == track_ref(&h)
```

- [ ] **Step 2:** Run `cargo nextest run --locked -p crack-music playing audit`. Expected: fails to compile (types undefined).
- [ ] **Step 3:** Implement `view.rs` and `playing.rs`. `playing.rs` carries `#![expect(clippy::disallowed_methods, reason = "the songbird reader: see clippy.toml")]` only if a banned method is actually needed; read metadata and requester through `track_data::{get_track_handle_metadata, get_requesting_user}`. Hold the `Call` lock only to clone the handles.
- [ ] **Step 4:** Rebuild `remote.rs` on top: `state_of_call` uses `queue_view` + `playback`; `summary_of`/`summarize` become `impl From<&QueueEntry> for TrackSummary`; `playback_flags(Option<&Playback>) -> (bool, bool)`. Every existing `remote.rs` test keeps its assertions.
- [ ] **Step 5:** Run `cargo nextest run --locked -p crack-music` and `cargo check --locked --workspace --all-targets`. Expected: pass.
- [ ] **Step 6:** Commit: `feat(music): plain read types for the queue`.

---

### Task 3: Queue listener, track signals and the playing-track handle

**Files:**
- Modify: `crack-music/src/music/playing.rs`
- Modify: `crack-music/src/music/view.rs` (plain event types)
- Modify: `crack-music/src/music/queue.rs` (new constructors returning `PlayingTrack`; old ones stay until Task 9)
- Modify: `crack-core/src/handlers/guarded.rs` (the panic guard moves to crack-music; this file keeps `add_global_handler` as a thin call into it, and `add_track_handler` stays until Task 9)

**Interfaces:**
- Consumes: `QueueEntry`, `entry_of` (Task 2); `crack_common::failure::FailReason::of(&PlayError)`.
- Produces, in `view.rs`:

```rust
#[derive(Debug, Clone, PartialEq)]
pub enum EndKind {
    Finished,                                         // PlayMode::End and anything not below
    Stopped,                                          // PlayMode::Stop (a skip or stop)
    Failed { reason: crack_common::failure::FailReason, error: String },   // PlayMode::Errored(e); error = e.to_string()
}
#[derive(Debug, Clone, PartialEq)]
pub struct Ending { pub play_time: Duration, pub position: Duration, pub kind: EndKind }
#[derive(Debug, Clone)]
pub struct TrackEnded { pub entry: QueueEntry, pub ending: Ending }

#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum SignalKind { Playable, Errored, Ended }
#[derive(Debug, Clone, PartialEq)] pub enum TrackSignal { Playable, Errored(Ending), Ended(Ending) }
#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum Watch { Keep, Cancel }
#[derive(Debug, Clone, PartialEq, Eq)] pub struct TrackGone(pub String);     // impl Display + Error
#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum SeekOutcome { Done, Failed, TimedOut }
```

- Produces, in `playing.rs`:

```rust
#[async_trait] pub trait QueueListener: Send + Sync + 'static {
    /// Every track in one songbird `End` event, in songbird's order.
    async fn tracks_ended(&self, ended: &[TrackEnded]);
}
/// Register `listener` for every track end on `call`, guarded against its panics.
pub fn watch_queue(call: &mut Call, listener: impl QueueListener);

#[async_trait] pub trait TrackListener: Send + Sync + 'static {
    async fn signal(&self, signal: &TrackSignal) -> Watch;
}
#[derive(Clone)] pub struct PlayingTrack { /* private: the songbird handle */ }
impl PlayingTrack {
    pub fn id(&self) -> uuid::Uuid;
    /// Arm `listener` for each of `on`, guarded. Err: the track has already ended.
    pub fn watch(&self, on: &[SignalKind], listener: Arc<dyn TrackListener>) -> Result<(), TrackGone>;
    /// songbird's seek, awaited with no timeout (as /gp and themes do today).
    pub async fn seek(&self, to: Duration) -> Result<(), TrackGone>;
    pub fn stop(&self) -> Result<(), TrackGone>;      // audited nowhere, as today
}
/// Seek the current track, bounded by ops::SEEK_TIMEOUT. `id` must still be current, else Failed.
pub async fn seek_current(call: &Arc<Mutex<Call>>, id: uuid::Uuid, to: Duration) -> SeekOutcome;
/// Set the current track's volume; a track that has just ended is not an error.
pub async fn set_current_volume(call: &Arc<Mutex<Call>>, volume: f32);
/// The panic guard, for crack-core's non-track handlers.
pub fn add_guarded_global<H: songbird::EventHandler + 'static>(call: &mut Call, event: songbird::Event, handler: H);
```

- Produces, in `queue.rs` (beside the existing functions):

```rust
pub async fn enqueue_playing_back(guard: &QueueGuard, call: &Arc<Mutex<Call>>, track: QueuedTrack, preload: Option<Duration>) -> PlayingTrack;   // same audit row as enqueue_track_back
pub fn play_theme_beside_queue(call: &mut Call, track: QueuedTrack, uuid: uuid::Uuid, volume: f32) -> PlayingTrack;                              // same as play_beside_queue
```

- [ ] **Step 1: Write failing tests** in `playing.rs`. Tests drive songbird the way `crack-core/src/handlers/guarded.rs`'s existing tests and `ops/test_support.rs` do (a standalone call; a track from a nonexistent file errors as it starts, which fires `Error` then `End`):

```rust
#[test] fn an_ending_maps_songbird_modes()
//  ending_of(&state(PlayMode::End)).kind == EndKind::Finished
//  ending_of(&state(PlayMode::Stop)).kind == EndKind::Stopped
//  ending_of(&state(PlayMode::Errored(PlayError::Parse(..)))).kind
//      == EndKind::Failed{ reason: FailReason::Format, error: <that error's to_string()> }
//  ending_of(&state(PlayMode::Play)).kind == EndKind::Finished     // still running reads as finished, as end_outcome does
//  play_time and position copied through
#[tokio::test] async fn the_queue_listener_hears_a_track_end_with_its_entry()
//  watch_queue with a listener that sends into an mpsc; enqueue a nonexistent-file track
//  (title "boom", requester 7) on a call whose driver runs (see guarded.rs tests for how);
//  recv within 5 s: ended.len() == 1, ended[0].entry.title() == Some("boom"),
//  matches!(ended[0].ending.kind, EndKind::Failed{..})
#[tokio::test] async fn a_panicking_queue_listener_does_not_stop_the_next_event()
//  listener panics on its first call and counts the second; two failing tracks → count == 1
#[tokio::test] async fn a_track_listener_hears_only_what_it_armed()
//  PlayingTrack::watch(&[SignalKind::Ended], l): l receives TrackSignal::Ended(_) and never Errored
#[tokio::test] async fn watch_cancel_disarms()
//  a listener returning Watch::Cancel on its first signal is not called again
#[tokio::test] async fn watching_an_ended_track_is_track_gone()
//  after the track's End has been observed, watch(..) is Err(TrackGone(_)) and stop() is Err(TrackGone(_))
#[tokio::test] async fn seek_current_refuses_an_id_that_is_not_current()
//  seek_current(&call, Uuid::new_v4(), 5s).await == SeekOutcome::Failed
```

- [ ] **Step 2:** Run `cargo nextest run --locked -p crack-music playing`. Expected: compile failure.
- [ ] **Step 3:** Implement. Move the `Guarded` wrapper and `panic_message` from `crack-core/src/handlers/guarded.rs` into `playing.rs`; `handlers::add_global_handler` becomes a call to `add_guarded_global`, and `handlers::add_track_handler` keeps working through a `pub(crate)`-free path (leave it wrapping songbird directly with the guard re-exported, until Task 9 deletes it). `watch_queue` registers `Event::Track(TrackEvent::End)` globally and calls the listener only for `EventContext::Track`. Signals map 1:1: `Playable`←`TrackEvent::Playable`, `Errored`←`TrackEvent::Error`, `Ended`←`TrackEvent::End`; `Watch::Cancel` maps to `Some(Event::Cancel)`. The existing guarded.rs tests keep passing.
- [ ] **Step 4:** Run `cargo nextest run --locked -p crack-music -p crack-core guarded playing`. Expected: pass.
- [ ] **Step 5:** Commit: `feat(music): queue listener, track signals and a playing-track handle`.

---

### Task 4: Display readers in crack-core

**Files (modify):**
- `crack-core/src/messaging/interface.rs` — `create_queue_page`, `create_queue_embed`, `read_card`, `now_playing_card`, `now_playing_status_card`, and their tests
- `crack-core/src/messaging/status.rs` — `show_now_playing_on` (~318)
- `crack-core/src/utils.rs` — `calculate_num_pages`, the `&mut TrackHandle` helpers at ~323/~334 (delete if unused after this task), `forget_queue_message` untouched
- `crack-core/src/poise_ext.rs` — `get_queue` (~69/~240) and the pause check (~311)
- `crack-core/src/commands/music/{queue.rs (display only, not the handler registration), nowplaying.rs, lyrics.rs, grab.rs, skip.rs}`
- `crack-core/src/commands/playlist/add_to_playlist.rs`
- `crack-core/src/commands/admin/debug.rs` (`queue_to_str`), `crack-core/src/commands/utility/debug.rs` (`play_mode` field)
- `crack-core/src/handlers/track_end.rs` — only `update_queue_messages`' parameter type

**Interfaces:**
- Consumes: `queue_view`, `current_entry`, `playback`, `QueueEntry`, `QueueView`, `Playback` (Task 2).
- Produces (new signatures later tasks call):

```rust
// messaging/interface.rs
pub async fn create_queue_embed(tracks: &[QueueEntry], page: usize) -> Card;
pub fn now_playing_card(track: &QueueEntry, playback: Option<Playback>) -> NowPlayingCard;
pub fn now_playing_status_card(track: &QueueEntry, playback: Option<Playback>, guild: GuildId) -> NowPlayingCard;
// utils.rs
pub fn calculate_num_pages(tracks: &[QueueEntry]) -> usize;      // or generic over a slice; keep its arithmetic
// handlers/track_end.rs
pub async fn update_queue_messages(transport: &dyn Transport, data: Arc<Data>, tracks: &[QueueEntry], guild_id: GuildId);
// poise_ext.rs
fn get_queue(self) -> impl Future<Output = Result<QueueView, CrackedError>>;
// commands/utility/debug.rs: `play_mode: PlayMode` becomes `playback: Option<Playback>`; its rendered text keeps the same words
```

- [ ] **Step 1:** Change the signatures above and update each function body to read the entry/playback instead of the handle. Callers fetch `(entry, playback)` with `current_entry` + `playback` where they used a handle + `get_info`. A read that was bounded by `TRACK_INFO_TIMEOUT` is now `playback(&call)`, which is already bounded.
- [ ] **Step 2:** Update the tests in these files: where a test took `current_queue()[0]`, it takes `queue_view(&call).await.entries[0]`; where it built a `TrackState`, it builds a `Playback`. Assertions on cards, pages and text are unchanged. In particular keep, with identical expected values: the queue-page tests, `the now playing card` tests around `interface.rs:650-760`, and the "offline driver" test near `interface.rs:1307`.
- [ ] **Step 3:** In the handlers that still receive songbird handles (`ModifyQueueHandler` until Task 6), convert with `queue_view(&self.call)` to call `update_queue_messages`.
- [ ] **Step 4:** Run `cargo nextest run --locked -p crack-core` and `cargo clippy --locked --workspace --all-targets -- -D warnings`. Expected: pass.
- [ ] **Step 5:** Verify the files listed above no longer name a banned type: `rg -n 'TrackHandle|TrackQueue|TrackState|PlayMode|LoopState' <those files>` prints nothing except `track_end.rs` (Task 6) and `commands/music/queue.rs`'s `TrackEvent` (Task 6).
- [ ] **Step 6:** Commit: `refactor(core): queue displays read plain entries`.

---

### Task 5: Add paths return plain entries

**Files (modify):**
- `crack-music/src/music/queue.rs` — `Inserted`, and new return types (below)
- `crack-music/src/music/ops/add.rs`, `ops/skip.rs`, and any `ops` outcome that exposes a `TrackHandle`
- `crack-core/src/music/queue_logged.rs` (`queue_track_front` ~163, `queue_track_back` ~201, `queue_resolved_list_back` ~364, ~493, `queue_query_list_offset` ~567 including its direct `modify_queue` at ~639)
- `crack-core/src/music/query_modes.rs` (trait methods at ~49/~56 and impls ~118/~136)
- `crack-core/src/commands/music/doplay.rs` (`now_playing` ~381, the reply builders ~388/~415/~479, `queue_ids` ~628, the before/after watch ~563–657, `calculate_time_until_play` ~1062, `length_of` ~1084, ~1164, and the tests from ~1276)
- `crack-core/src/commands/music/dosearch.rs`, `crack-core/src/commands/playlist/loadspotify.rs` if they consume those returns
- `crack-core/src/handlers/track_end.rs` — `queue_query`/`enqueue_resolved_autoplay` return type only

**Interfaces:**
- Consumes: Task 2 types; Task 4's display functions.
- Produces:

```rust
// crack-music queue.rs
pub struct Inserted { pub entries: Vec<QueueEntry> }             // was handles: Vec<TrackHandle>; count() unchanged
pub async fn queue_resolved_track_back(..) -> Result<QueueView, CrackedError>;
pub async fn enqueue_resolved_track_next(..) -> Result<QueueEntry, CrackedError>;
pub async fn queue_track_ready_front(..) -> Result<QueueView, CrackedError>;
pub async fn _queue_track_ready_back(..) -> Result<QueueView, CrackedError>;
pub async fn enqueue_input_back(..) -> QueueEntry;
pub async fn force_skip_top_track(..) -> Result<QueueView, CrackedError>;
// arguments are unchanged. enqueue_track_back (returns TrackHandle) stays until Task 8/9.

// crack-core
// every fn in queue_logged.rs / query_modes.rs that returned Vec<TrackHandle> returns QueueView
pub async fn queue_query(data: &Data, guild_id: GuildId, query: QueryType, call: Arc<Mutex<Call>>) -> Result<QueueEntry, CrackedError>;
async fn calculate_time_until_play(queue: &QueueView, playback: Option<Playback>, mode: Mode) -> Option<Duration>;
```

- [ ] **Step 1:** Change the crack-music return types. Inside `queue.rs` the functions keep working on handles and convert at the return with `entry_of`/`queue_view`. Note `force_skip_top_track` is called with the `Call` lock held: build its view from the handles it already has rather than re-locking. `ops::Added`, `ops::Skipped` and any other outcome carrying a handle carry `QueueEntry` instead.
- [ ] **Step 2:** Move `queue_query_list_offset`'s direct `handler.queue().modify_queue(..)` (queue_logged.rs ~639) behind a crack-music primitive if it is not one already; it must record the same audit rows as today (read the existing `#[expect]` there to see what it claims).
- [ ] **Step 3:** Update crack-core callers and `doplay.rs`. `calculate_time_until_play` keeps its arithmetic exactly: position of the current track from `Playback` (unknown reads as it does today on a timeout), durations from `QueueEntry::duration()`.
- [ ] **Step 4:** Update tests. `ops/add.rs` tests' helpers `requester_of`/`url_of` read the view. `doplay.rs`'s `queue_of(lengths)` helper returns `(Arc<Mutex<Call>>, QueueView)`. The pinned-surface test in `queue_logged.rs` (~726–800, which scans this file's `pub async fn` names) must still pass unmodified. All expected values unchanged.
- [ ] **Step 5:** Run `cargo nextest run --locked -p crack-music -p crack-core` and clippy as in Global Constraints. Expected: pass.
- [ ] **Step 6:** Verify: `rg -n 'TrackHandle' crack-core/src/music/queue_logged.rs crack-core/src/music/query_modes.rs crack-core/src/commands/music/doplay.rs` prints nothing.
- [ ] **Step 7:** Commit: `refactor: adding to the queue returns plain entries`.

---

### Task 6: Track-end handling through the queue listener

**Files (modify):**
- `crack-core/src/handlers/track_end.rs` (`TrackEndHandler`, `ModifyQueueHandler`, `get_track_states_union`, `end_outcome`, `without_themes` call site, `next_autoplay_track`, tests)
- `crack-core/src/messaging/track_failed.rs` (`failures` ~126 and tests ~400–425)
- `crack-core/src/handlers/idle.rs` (~51–75)
- `crack-core/src/handlers/metrics_sampler.rs` (~140–165, `is_playing`)
- `crack-core/src/commands/music_utils.rs` (~59–80: registration)
- `crack-core/src/commands/music/queue.rs` (~94: registration)

**Interfaces:**
- Consumes: `QueueListener`, `watch_queue`, `TrackEnded`, `EndKind`, `set_current_volume`, `playback`, `queue_view` (Tasks 2–3); `update_queue_messages(&[QueueEntry])` (Task 4).
- Produces:

```rust
impl QueueListener for TrackEndHandler      // same fields, same logic
impl QueueListener for ModifyQueueHandler   // sets volume via set_current_volume, then update_queue_messages
pub fn failures(ended: &[TrackEnded]) -> Vec<Failure>;           // track_failed.rs; no longer async
fn end_outcome(kind: &EndKind) -> EndOutcome;                    // Failed→Errored, Stopped→Skipped, Finished→Finished
```

- [ ] **Step 1: Rewrite the tests' inputs first.** In `track_failed.rs` tests build `TrackEnded { entry, ending }` values instead of `(TrackState, TrackHandle)` pairs; in `track_end.rs` tests likewise. Every assertion (which failures are listed, titles, `FailReason`s, `EndOutcome`s, `TrackEndStatus`, the theme tests around ~700–730) keeps its expected value. Run them: expected compile failure.
- [ ] **Step 2:** Convert both handlers to `QueueListener`. In `TrackEndHandler::tracks_ended`, keep the order of operations of today's `act` exactly: theme filter (`without_themes(&economy, ended, |t| t.entry.id)`, return if `None`) → metrics per track → autoplay/autopause settings → forget skip votes → `/gp` early return → autopause → failure notice → autoplay-disabled-on-error (`any(kind is Failed)`) → status decision → autoplay tail. `next_autoplay_track` takes `Option<QueueEntry>` and reads its `meta`; a missing `meta` logs what "no metadata on the ended track" logs today.
- [ ] **Step 3:** `failures` logs `track {id} failed: {error}` at info with the full error text, as today, and takes `reason` from `EndKind::Failed`.
- [ ] **Step 4:** Registration: `music_utils.rs` and `commands/music/queue.rs` call `watch_queue(&mut handler, TrackEndHandler{..})` / `watch_queue(.., ModifyQueueHandler{..})` in place of `add_global_handler(.., Event::Track(TrackEvent::End), ..)`. `remove_all_global_events()` still clears them.
- [ ] **Step 5:** `idle.rs`: the periodic handler no longer matches `EventContext::Track`. It finds the guild's call as the rest of the handler already does (`manager`), and `bot_is_playing = playback(&call).await.is_some_and(|p| p.playing)`. Read the rest of `act` to keep its counting and cancel rules identical; if the handler relied on the track list for anything else, report it. `metrics_sampler.rs`: `playing` comes from `playback(&call)`; drop `is_playing(&PlayMode)` or retype it to `Playback`, keeping its test's expectations.
- [ ] **Step 6:** Run `cargo nextest run --locked -p crack-core` and clippy. Expected: pass.
- [ ] **Step 7:** Verify: `rg -n 'TrackHandle|TrackState|PlayMode|LoopState|TrackEvent' crack-core/src/handlers crack-core/src/messaging crack-core/src/commands/music_utils.rs crack-core/src/commands/music/queue.rs` prints only `handlers/guarded.rs`.
- [ ] **Step 8:** Commit: `refactor(core): track ends arrive as plain events`.

---

### Task 7: Queue resume

**Files (modify):** `crack-core/src/music/resume.rs`

**Interfaces:**
- Consumes: `queue_view`, `playback`, `Playback`, `QueueEntry`, `seek_current`, `SeekOutcome` (Tasks 2–3); the Task 5 return types.
- Produces: `resume.rs`'s own `SeekOutcome` is replaced by `crack_music::music::view::SeekOutcome` (`Done`, `Failed`, `TimedOut`); `restore`'s injected seek becomes `F: FnOnce(uuid::Uuid, Duration) -> Fut` where `Fut: Future<Output = SeekOutcome>`; `seek_for_real` is `|id, to| seek_current(&call, id, to)`.

- [ ] **Step 1:** Retype the tests: `read_state`/`current_state` take `Option<Playback>`; the restore tests' fake seeks receive an id. Keep every assertion, in particular `a_failed_seek_requeues_the_current_track_first`, `a_timed_out_seek_leaves_the_track_where_it_is`, `no_seek_for_a_track_that_had_barely_started`, `a_dropped_current_track_does_not_lend_its_position_to_the_next`. Run: expected compile failure.
- [ ] **Step 2:** Implement: the snapshot is written from `queue_view` + `playback`; `SnapshotTrack` fields come from `QueueEntry` (`requester_id()` gives the stored `Some(1)` for autoplay, `None` when unreadable, as today). The "is the track still queued after a failed seek" check (~286–293) compares ids from `queue_view(..).ids()`.
- [ ] **Step 3:** Run `cargo nextest run --locked -p crack-core resume`. Expected: pass.
- [ ] **Step 4:** Verify `rg -n 'TrackHandle|current_queue|get_info' crack-core/src/music/resume.rs` prints nothing. Commit: `refactor(core): queue resume reads and seeks by entry id`.

---

### Task 8: `/gp` and walk-on themes on the playing-track handle

**Files (modify):**
- `crack-core/src/commands/music/gp/playback.rs` (`gp_played` ~58, `gp_play_track` ~348–530, `gp_spawn_clip_timer` ~547, `GpTrackEndHandler`, `GpClipStartHandler` ~577)
- `crack-core/src/commands/music/gp/test_glue.rs` (~64–135)
- `crack-core/src/economy/walk_on.rs` (~233–290, `stop_theme` ~386, `ClipSignal` ~393, `leave_if_idle` ~352)

**Interfaces:**
- Consumes: `PlayingTrack`, `TrackListener`, `TrackSignal`, `SignalKind`, `Watch`, `Ending`, `EndKind`, `enqueue_playing_back`, `play_theme_beside_queue`, `queue_len` (Tasks 2–3).
- Produces:

```rust
pub(in crate::commands::music::gp) fn gp_played(ending: &Ending, intended: Option<Duration>) -> GpPlayed;
// Heard unless ending.kind is Failed; then Never / CutShort / Heard by ending.play_time against
// GP_DEAD_LINK and gp_min_played(intended), exactly as today.
impl TrackListener for GpTrackEndHandler       // armed for [SignalKind::Ended, SignalKind::Errored]
impl TrackListener for GpClipStartHandler      // armed for [SignalKind::Playable]; returns Watch::Cancel
impl TrackListener for ClipSignal              // walk_on.rs, one per signal kind as today
```

- [ ] **Step 1:** Retype `test_glue.rs`: its `errored(play_time)` helper and the `TrackState` literals become `Ending` values (`kind: EndKind::Failed{..}`, `EndKind::Finished`). Every `assert_eq!(gp_played(..), ..)` keeps its expected result. Run `cargo nextest run --locked -p crack-core gp`: expected compile failure.
- [ ] **Step 2:** `/gp`: `gp_play_track` enqueues with `enqueue_playing_back` and arms through `PlayingTrack::watch`, still before the first await after the enqueue. A `TrackGone` from `watch` takes the same `gp_abort` path with the same message text as the `TrackResult` error does today; a `TrackGone` from `seek` takes the same `gp_spawn_advance(.., GpPlayed::Never)` path. The clip timer holds a `PlayingTrack` and calls `stop()`. Whatever `GpTrackEndHandler::act` reads from `EventContext` it now reads from the `TrackSignal`'s `Ending`; keep its dedupe between `Errored` and `Ended`.
- [ ] **Step 3:** Themes: `play_theme_beside_queue` + `watch`; `stop_theme(&PlayingTrack, guild)`; `leave_if_idle` reads emptiness with `queue_len(&call).await == 0` and the channel from the call. The `#[expect(clippy::disallowed_methods)]` on `stop_theme` and `gp_spawn_clip_timer` go away if nothing banned remains.
- [ ] **Step 4:** Run `cargo nextest run --locked -p crack-core` and clippy. Expected: pass.
- [ ] **Step 5:** Verify `rg -n 'TrackHandle|TrackState|PlayMode|TrackEvent|add_track_handler' crack-core/src/commands/music/gp crack-core/src/economy` prints nothing (comments that mention `TrackEvent::End` in prose may stay). Commit: `refactor(core): /gp and walk-on themes watch a playing track`.

---

### Task 9: Close the old surface, turn on the lint, v0.50.0

**Files:**
- Modify: `clippy.toml`, `crack-music/src/music/{queue.rs, track_data.rs, playing.rs, audit.rs, remote.rs, mod.rs}`, `crack-music/src/music/ops/mod.rs` (+ submodules), `crack-core/src/handlers/guarded.rs`, `crack-core/src/utils.rs`, `crack-core/src/commands/music/stop.rs` and `gp/commands.rs` (prose comments only), `Cargo.toml` (workspace version), `Cargo.lock`, `CHANGELOG.md`
- Any straggler the lint finds

**Interfaces:**
- Consumes: everything above.
- Produces: no public item of crack-music outside `music::queue`, `music::track_data`, `music::playing` and `music::ops` names a banned type in its signature; `ops`' public functions and outcomes name none either (their `*_on` variants may keep `&Arc<Mutex<Call>>`).

- [ ] **Step 1:** Add to `clippy.toml`, with a comment block in the file's existing style explaining why (the queue is being taken over; spec path; "the songbird player" modules are the only ones allowed):

```toml
disallowed-types = [
    { path = "songbird::tracks::Track", reason = "only crack-music's queue modules name songbird tracks; read through music::playing and music::view" },
    { path = "songbird::tracks::TrackHandle", reason = "read through music::playing (queue_view, current_entry, playback) and control through PlayingTrack" },
    { path = "songbird::tracks::TrackQueue", reason = "read through music::playing::queue_view; change through music::ops" },
    { path = "songbird::tracks::TrackState", reason = "read music::view::Playback or music::view::Ending" },
    { path = "songbird::tracks::PlayMode", reason = "read music::view::Playback or music::view::EndKind" },
    { path = "songbird::tracks::LoopState", reason = "read music::view::Playback::looping" },
    { path = "songbird::events::TrackEvent", reason = "listen through music::playing::watch_queue or PlayingTrack::watch" },
]
```

If clippy resolves `TrackEvent` under a different canonical path (check with a deliberate use in crack-core and see whether it fires), use the path that fires.
- [ ] **Step 2:** Run clippy. For each hit outside the allowed modules, migrate it to the Task 2–3 API. Inside the allowed modules add one module-level `#![expect(clippy::disallowed_types, reason = "...")]` each (`queue.rs`, `track_data.rs`, `playing.rs`, `ops/mod.rs` or the specific ops submodules that need it). No other `#[expect]` for this lint may be added without listing it, with its reason, in the commit message.
- [ ] **Step 3:** Remove what is now unused: `enqueue_track_back` and `play_beside_queue` (superseded in Task 3), `handlers::add_track_handler`, `audit::track_ref` from the public surface if only `queue.rs` uses it, `utils.rs` handle helpers, `remote`'s handle-taking helpers. Trim `clippy.toml` `disallowed-methods` entries only where the reason text points at a function that no longer exists; rewrite those reasons to name the new function. Do not remove a ban.
- [ ] **Step 4:** Confirm the lint bites: temporarily add `fn _probe(_: songbird::tracks::TrackHandle) {}` to `crack-core/src/lib.rs`, run clippy, see the `disallowed_types` error naming the reason above, and remove the probe.
- [ ] **Step 5:** Set the workspace version to `0.50.0` in `Cargo.toml` (the one place it lives), run `cargo check --locked --workspace` — it will fail on the lock; run `cargo check --workspace --offline` once to update only the workspace members' versions in `Cargo.lock`, and confirm with `git diff Cargo.lock` that nothing but the workspace crates' `version` lines changed.
- [ ] **Step 6:** `CHANGELOG.md`: under `## Unreleased` add one entry, then rename the heading to `## v0.50.0 (2026-12-08)` and start a new empty `## Unreleased` above it, as the file's header describes. Entry text: "Internal: the queue's readers and track-end handling no longer use songbird's track types directly. First step toward a queue the bot owns (#398). No change in behaviour." Run `python3 scripts/check_changelog.py` if it takes no arguments (read it first).
- [ ] **Step 7:** Run the whole suite: `cargo nextest run --locked --workspace`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`. Expected: all pass.
- [ ] **Step 8:** Commit: `v0.50.0: queue reads and track events through our own types`.
